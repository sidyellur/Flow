# Local Flow and Git with a full working copy

This test follows one person recording changes in an existing directory on one machine. Each tool gets its own complete copy of the same files. Commands run without a server, credentials or network traffic. No Git repository backs the Flow checkout. See [the server comparison](RESULTS.md) for concurrent workspaces and integration.

## Results

**Git finished the typical text edit cycle faster at both sizes.** At 1,000 files the median took 22.5 ms with Git and 44.2 ms with Flow. At 10,000 files the medians were 57.5 ms and 284.1 ms. History was close at both sizes. All correctness checks passed.

Each cell gives the **median / p95 in milliseconds**. The [1,000-file run](results/offline-1000.json) had four fresh trials with 20 text edits and 20 binary replacements each. The [10,000-file run](results/offline-10000.json) had two fresh trials with ten of each. That gives 80 and 20 samples respectively for repeated operations. Each of the first three rows has only four or two samples.

| Operation | Flow 1k | Git 1k | Flow 10k | Git 10k |
| --- | ---: | ---: | ---: | ---: |
| Initialize | 7.90 / 9.85 | 3.95 / 9.18 | 25.09 / 36.84 | 8.98 / 13.62 |
| Import | 380.71 / 504.33 | 168.59 / 291.90 | 3,619.12 / 3,860.43 | 3,049.03 / 3,393.29 |
| First status | 13.09 / 15.80 | 8.95 / 83.10 | 94.88 / 95.46 | 12.10 / 12.38 |
| Dirty status | 6.36 / 13.53 | 4.38 / 9.48 | 48.48 / 62.64 | 14.60 / 36.66 |
| Diff | 6.05 / 9.12 | 2.68 / 5.22 | 47.48 / 63.78 | 8.13 / 14.55 |
| Tracked save | 21.35 / 41.58 | 8.35 / 15.21 | 130.42 / 153.93 | 19.14 / 53.45 |
| Clean status | 6.84 / 11.55 | 3.66 / 6.25 | 49.69 / 54.95 | 13.97 / 32.25 |
| History | 2.13 / 3.62 | 1.85 / 3.36 | 2.08 / 2.86 | 1.92 / 3.82 |
| **Text cycle** | 44.23 / 71.74 | 22.49 / 33.98 | 284.06 / 315.60 | 57.51 / 156.34 |
| Binary replacement | 25.38 / 34.82 | 16.51 / 22.55 | 133.33 / 143.82 | 33.73 / 41.54 |

At 10,000 files, a one-file save took about 6.8 times as long with Flow. Flow still traverses the working copy and reads and hashes file contents on save. Its working file index can skip unchanged content on subsequent status and diff calls, but those commands still traverse the tree. Git can reuse cached file metadata during a commit. Import also depends on filesystem sync costs and on whether Git decides to pack its objects.

### Median metadata storage in MiB

| Files and phase | Flow apparent | Flow allocated | Git apparent | Git allocated |
| --- | ---: | ---: | ---: | ---: |
| 1,000 after import | 0.17 | 5.07 | 0.25 | 5.23 |
| 1,000 after 40 edits | 1.85 | 7.71 | 1.58 | 7.13 |
| 10,000 after import | 1.18 | 40.93 | 2.24 | 2.37 |
| 10,000 after 20 edits | 2.11 | 42.33 | 2.94 | 3.56 |

Git automatically packed the larger fixture. Flow stored each object separately. At 10,000 files, the Flow metadata contained fewer bytes in total but consumed about 12 times as much allocated space after edits. See the packing settings below before interpreting import times.

### Earlier builds

The [first local release build](results/offline-before.json) ran the same four 1,000-file trials. Flow's median import dropped from 962 to 337 ms and median history from 9.92 to 2.15 ms in the [second build](results/offline-shared-1000.json) after parallel object writes, shared snapshot chunks and a separate revision summary path. The median tracked save went from 21.8 to 22.9 ms.

The final build added a working file index for status and diff. At 1,000 files the median dirty status dropped from 11.0 to 6.4 ms and diff from 10.6 to 6.1 ms. Tracked saves still took 21.4 ms. At 10,000 files the median text cycle fell from [411 ms before indexing](results/offline-shared-10000.json) to 284 ms. These are observations from separate runs on a shared host. Git's 1,000-file import median also moved from 203 to 139 to 169 ms. The runs do not isolate any individual change.

Tests used a release build of Flow 0.2.0, Git 2.56.1 and Python 3.12.14 on Debian 13 with an AMD EPYC 9V74, a four-CPU quota and an overlay filesystem. Results describe this synthetic workload. They give little evidence about other filesystems, large media, long histories or simultaneous writers.

## Reproduce

Run from the project root on Linux with Git, Python 3.9 or later and GNU `du`. Build once if the release CLI is missing.

```sh
cargo build --locked --release --bin flow
export FLOW_BIN="$PWD/target/release/flow"
python3 benchmarks/offline.py --files 1000 --trials 4 --edits 20 --out /tmp/flow-1000.json
python3 benchmarks/offline.py --files 10000 --trials 2 --edits 10 --out /tmp/flow-10000.json
```

Use `--temp-dir DIR` to select an existing directory on the filesystem you want to test, outside any Flow checkout. Each trial creates and removes a private temporary directory there. The default follows Python's temporary directory selection. Use `--system flow` or `--system git` for a single-tool run. The script exits on command or verification failure and writes results only after all trials pass.

## What the times include

| Step | Flow | Git |
| --- | --- | --- |
| Initialize | `flow init` | `git init -q -b main` |
| Import existing files | `flow save Seed` | `git add -A` then `git commit -qm Seed` |
| First, dirty and clean status | `flow status` | `git status --porcelain` |
| Text diff | `flow diff` | `git diff` |
| Save one tracked edit | `flow save MESSAGE` | `git commit -qam MESSAGE` |
| Recent history | `flow history` | `git log --oneline -100` |
| Save a binary addition and deletion | `flow save MESSAGE` | `git add -A` then `git commit -qm MESSAGE` |

Each trial starts with unique 512-byte text files in groups of 100, plus one 64 KiB binary. Text lines contain their path and repetitive padding. Binary data comes from a seeded pseudorandom generator. The file count includes the binary.

After the initial import and first status, each edit overwrites a tracked text file with new content of the same length. The driver checks dirty status, diffs the edit, saves it, checks clean status and lists history. The text cycle sums those five command durations per edit before computing percentiles. History grows over the trial. Git prints abbreviated log entries and Flow includes the full ID, time and author.

The second phase runs the same number of saves, each deleting the previous binary and adding a new one under a fresh name. It skips the pre-save status and diff. Each two-command Git result sums the paired durations before computing percentiles.

Each command starts a fresh process with captured output, an isolated home and no inherited Flow settings. The driver alternates which tool goes first across trials and edits. Git runs without global or system configuration and uses default automatic packing thresholds. We set `gc.autoDetach=false` and `maintenance.autoDetach=false` to charge any automatic packing to its triggering command and finish it before measuring disk usage. Default Git can return sooner by doing this work in the background.

Fresh repositories measure first use. Executables and data can already be in the OS page cache because the driver checks versions and creates the files immediately beforehand. Repeated commands benefit from caches. No OS caches are dropped. Elapsed wall times include process startup and output capture. Fixture generation, external file edits, disk accounting and correctness checks are excluded. JSON records individual samples, medians and nearest-rank p95s. Initialization, import and first status have few samples, so their p95 is simply the maximum.

## Correctness and storage

The driver checks expected dirty paths, diff contents, clean status and history messages. After all saves it compares every working file's bytes and path with the expected tree, checks every saved revision's edited file with `show`, restores the seed revision and compares every restored file with the original fixture. It also checks Git's final tracked paths and rejects a Flow checkout that created `.git`.

Storage covers the complete `.flow` or `.git` directory including indexes, references and history. GNU `du -sb` reports apparent bytes and `du -sB1` reports allocated bytes. Small loose objects can each occupy a filesystem block. The identical working files are excluded.
