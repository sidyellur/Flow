# Local Flow and Git with a full working copy

**Flow 0.3.0 imported the existing files faster. Git finished the repeated text edit cycle faster.** At 10,000 files, Flow's median cycle improved from 302.3 ms in 0.2.0 to 105.0 ms. Git took 67.5 ms in the final pairing. Flow used less allocated storage after explicit maintenance. Before maintenance the storage advantage depended on how many edits had accumulated.

This is one developer working offline on a shared Linux host. See [server measurements](RESULTS.md) for concurrent writers. All correctness checks passed.

## Flow 0.3.0 and Git 2.56.1

Each cell gives **median / p95 in milliseconds**. At 1,000 files we ran four fresh trials of 20 text edits and 20 binary replacements. At 10,000 files we ran two trials of ten each. That gives 80 and 20 samples per repeated operation. Initialization, import and first status each have only four or two samples, so their p95 is the maximum.

| Operation | Flow 1k | Git 1k | Flow 10k | Git 10k |
| --- | ---: | ---: | ---: | ---: |
| Initialize | 10.2 / 16.1 | 9.1 / 10.1 | 12.0 / 15.5 | 6.5 / 8.7 |
| Import files | 39.6 / 52.9 | 269.9 / 335.2 | 240.5 / 270.4 | 2,625.5 / 3,102.0 |
| First status | 4.5 / 14.3 | 8.7 / 16.1 | 18.4 / 19.8 | 16.6 / 20.5 |
| Dirty status | 4.1 / 7.2 | 4.6 / 12.9 | 18.5 / 39.1 | 15.5 / 31.0 |
| Text diff | 4.2 / 8.5 | 3.0 / 9.2 | 19.6 / 34.7 | 8.3 / 11.8 |
| Tracked save | 16.3 / 27.1 | 10.8 / 26.3 | 40.4 / 109.9 | 20.3 / 24.6 |
| Clean status | 4.2 / 8.6 | 4.3 / 11.4 | 18.5 / 43.7 | 15.8 / 35.5 |
| History | 1.9 / 4.0 | 2.0 / 3.5 | 2.1 / 5.4 | 2.2 / 3.1 |
| **Text cycle** | 32.4 / 55.4 | 24.8 / 66.1 | 105.0 / 185.1 | 67.5 / 88.0 |
| Binary replacement | 15.4 / 27.1 | 16.1 / 22.6 | 37.7 / 49.4 | 40.3 / 49.3 |

**Automatic packing is included in import.** Flow wrote one pack directly at both sizes. Git packed only the 10,000-file fixture. Git uses its default packing thresholds with `gc.autoDetach=false` and `maintenance.autoDetach=false` so background work finishes before the next measurement. Default Git can return sooner. These fixtures favor batching many small, compressible files.

## What changed

Each build ran against fresh Git controls. Links open raw trial data. Times are medians in milliseconds. The last column is allocated Flow metadata storage after the edits, before explicit maintenance.

| Files | Build | Flow import | Flow save | Flow binary | Flow cycle | Git save | Git cycle | Flow MiB |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | [0.2.0](results/packing/v020-1000.json) | 366.4 | 22.7 | 25.6 | 45.1 | 9.5 | 23.6 | 7.72 |
| 1,000 | [Incremental](results/packing/incremental-1000.json) | 488.0 | 17.5 | 17.8 | 32.1 | 10.5 | 24.8 | 7.72 |
| 1,000 | [Incremental + packing](results/packing/packed-1000.json) | 39.9 | 16.5 | 16.1 | 31.8 | 11.1 | 25.1 | 3.28 |
| 1,000 | [Final](results/packing/final-1000.json) | 39.6 | 16.3 | 15.4 | 32.4 | 10.8 | 24.8 | 3.28 |
| 10,000 | [0.2.0](results/packing/v020-10000.json) | 3,270.5 | 143.3 | 143.2 | 302.3 | 19.6 | 63.6 | 42.34 |
| 10,000 | [Incremental](results/packing/incremental-10000.json) | 3,275.3 | 66.6 | 74.1 | 135.7 | 20.6 | 62.9 | 42.33 |
| 10,000 | [Incremental + packing](results/packing/packed-10000.json) | 256.5 | 43.5 | 43.9 | 116.0 | 19.6 | 65.7 | 2.94 |
| 10,000 | [Final](results/packing/final-10000.json) | 240.5 | 40.4 | 37.7 | 105.0 | 20.3 | 67.5 | 2.94 |

The incremental build reused unchanged tracked files on Linux and compared ordered snapshots in one pass. The next build wrote large batches directly to compressed storage. The final build loaded snapshot chunks in parallel, optimized the file scan and reused verified chunks during save. Flow still traverses the working tree. With 10,000 files, a one-file save took about twice as long as Git at the median, with a wider gap at p95.

The baseline used the shipped 0.2.0 binary. These fresh trials are separate from the [earlier 1,000-file](results/offline-1000.json) and [10,000-file](results/offline-10000.json) tests. Host load and storage latency varied. Git's 1,000-file import median moved from 174 to 382 to 478 to 270 ms across the four runs. Small differences need more trials.

## Explicit maintenance

After the ordinary workload we separately timed `flow pack` and `git gc --quiet` on those same repositories. These commands do different work. The final Flow build verifies history and writes separate packs for blobs, revisions and operations. Git also runs housekeeping. This comparison describes the resulting storage costs for each tool.

| Files | Tool | After import | After edits | After maintenance | Apparent after maintenance | Maintenance ms |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 1,000 | Flow | 0.26 | 3.28 | 1.55 | 1.51 | 84.2 |
| 1,000 | Git | 5.23 | 7.13 | 1.69 | 1.56 | 241.2 |
| 10,000 | Flow | 1.36 | 2.94 | 1.94 | 1.90 | 276.4 |
| 10,000 | Git | 2.37 | 3.56 | 2.73 | 2.61 | 125.0 |

Sizes are median MiB for the entire `.flow` or `.git` directory, excluding working files. GNU `du -sB1` measures allocated bytes, including filesystem block overhead. `du -sb` measures apparent bytes. The 1,000-file trial includes twice as many new binary versions as the 10,000-file trial. The first packed build compacted blobs only. Its post-maintenance storage was 2.39 MiB at 1,000 files and 2.44 MiB at 10,000.

### Longer run at 10,000 files

We checked the high save p95 in [three additional trials](results/packing/long-10000.json) of 40 text edits and 40 binary replacements each. Across 120 tracked saves, Flow measured 34.0 ms median and 60.1 ms p95. Git measured 19.7 and 30.5 ms. Two Flow saves exceeded 100 ms in each experiment, out of 20 in the original and 120 here. Median text cycles took 88.5 ms with Flow and 62.6 ms with Git. After 80 edits, Git used less space at 6.86 MiB against Flow's 7.40 MiB. Explicit maintenance reduced these to 4.66 MiB for Git and 4.06 MiB for Flow. These trials are separate from the main tables.

## Reproduce

Use x86-64 Linux, Git, GNU coreutils and tar, Python 3.9+ and the Rust toolchain. Run from this checkout so each binary uses the same driver. The 0.2.0 package builds both the CLI and server. Later trials built the CLI only. For a quick test run `FLOW_BIN=target/release/flow python3 benchmarks/offline.py --pack` after building the current CLI.

```bash
set -eu
scratch=$(mktemp -d)
export CARGO_TARGET_DIR="$scratch/target"
export FLOW_BIN="$CARGO_TARGET_DIR/release/flow"

run_pair() {
    name=$1
    revision=$2
    shift 2
    git worktree add -q --detach "$scratch/src" "$revision"
    if [ "$name" = v020 ]; then
        sh "$scratch/src/scripts/package.sh" "$scratch"
    else
        cargo build --release --locked -p flow-cli --manifest-path "$scratch/src/Cargo.toml"
    fi
    for size in 1000 10000; do
        if [ "$size" = 1000 ]; then
            trials=4
            edits=20
        else
            trials=2
            edits=10
        fi
        python3 benchmarks/offline.py --files "$size" --trials "$trials" --edits "$edits" \
            --temp-dir "$scratch" --out "$scratch/$name-$size.json" "$@"
    done
    git worktree remove "$scratch/src"
}

run_pair v020 04343fe
run_pair incremental 41c5016
run_pair packed ed3525c --pack
run_pair final f7b3acd --pack
python3 benchmarks/offline.py --files 10000 --trials 3 --edits 40 --pack \
    --temp-dir "$scratch" --out "$scratch/long-10000.json"
printf 'Results in %s\n' "$scratch"
```

The driver creates and removes fresh fixture directories. The script keeps JSON and build outputs under `$scratch`. Choose the filesystem by setting `TMPDIR` outside any Flow checkout. Run `--system flow` or `--system git` to test only one executable.

<details>
<summary>SHA-256 of the four CLI binaries tested on this host</summary>

These identify the tested binaries. Rebuilds can differ with toolchain and build path.

```text
67c871e18ad39d0828c4538a213fcedd763b2da7914be6585cf0631c9f16932b  v020
c8bc31cc57918c5c8cc6a986c72beeb622e87b4242d61d7a526392052550bc2d  incremental
a9c0ad641b205bab8417a3bc2e41f37df2c2614c4a185fffd5b1bb55a3a72227  packed
34d55dc131d9f70921685fc42e1e899886b6a8c59be9c00386030340a61b7e6e  final
```

</details>

## Protocol

- Each tool gets a separate directory with unique 512-byte text files in groups of 100 and one seeded 64 KiB binary. The text includes a unique path and repetitive padding. The file count includes the binary. Each invocation starts a fresh process with captured output, isolated home, no server and no inherited Flow credentials.
- Import means the first save of an existing directory after initialization. Flow uses `flow save`. Git uses `git add -A` and `git commit -qm`. Git uses `git commit -qam` for a tracked edit and both commands for a binary replacement. Each replacement deletes one binary and adds fresh content under a different path.
- One text cycle changes a tracked file without changing its length, checks dirty status, runs diff, saves, checks clean status and lists history. The driver adds the five paired command times before computing percentiles. Git uses `status --porcelain` and `log --oneline -100`. Flow uses `status` and `history`. The binary phase times only saves.
- The driver alternates which tool goes first across trials and edits. Wall times include process startup and output capture. File generation, edits and correctness checks are untimed. Fresh repositories can benefit from the OS page cache. We ran with an AMD EPYC 9V74, a four-CPU quota, Debian 13, overlay storage, Git 2.56.1 and Python 3.12.14.
- Checks cover dirty paths, diff contents, clean status, history, every saved edit's exact bytes and both final and restored seed trees. The explicit maintenance test also checks `flow doctor` and `git fsck --full`, then verifies the same revision IDs and saved bytes again.
