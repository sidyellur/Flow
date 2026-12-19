# Comparing Flow and Git

See [hybrid teams](HYBRID.md) for the ten-owner comparisons with Git and [everyday saves and history](HYBRID-SOLO.md) for the 0.5 CLI and server measurements.

For a single developer with a full working copy, see [filesystem monitoring](MONITOR.md) for everyday edits and [the earlier local comparison](OFFLINE.md) for automatic packing, separate manual maintenance and disk usage. Local tests require no server or credentials.

The [server results](RESULTS.md) and instructions below cover many independent assignments sharing a starting revision. These workloads exercise small, sparse edits and a single integration target. They exclude compilation, tests, model inference, bulk checkouts and remote hosting.

## Track the hybrid comparison

Run `python3 benchmarks/hybrid_report.py` to validate the recorded matrix and print CSV for all eight comparisons. Pass a results directory to check a new run with the same filenames and workload sizes. The report compares save through eventual integration, including recovery when contested. A positive `flow_time_saved_pct` means Flow used less wall time. Opening and provisioning are excluded. Keep host, storage, concurrency and tool versions with each new report.

## One developer at a terminal

For a separate CLI comparison, start a disposable loopback server with an administrator token. Supply `FLOW_URL` and `FLOW_TOKEN` in the environment. Both Git and Python 3.10+ are required. From the source checkout, run the following command.

```sh
FLOW_BIN=target/release/flow python3 benchmarks/solo.py --files 1000 --edits 30
```

This creates an isolated Flow repository and a temporary Git repository with a local bare remote. The initial 1,000 unique 512-byte files and setup are outside the timed loop. Each round changes one tracked file and alternates which client runs first. Flow runs `status`, `save`, and `submit`. Git runs `status --porcelain`, `commit -am`, and `push` to its local remote. The driver checks the published bytes after every edit and reopens each final project for a full byte comparison. Times include process startup. The Flow repository remains on the server.

## Run it

Use Linux, Python 3.10+ with the standard library and a recent Git (2.43 or newer recommended). Start an isolated release build of Flow with a disposable PostgreSQL database and object directory. Set `FLOW_URL` and `FLOW_TOKEN` as in the project quickstart. The HTTP client sends the bearer credential to that URL. Only use trusted destinations. Benchmark runs create new repositories and retain them for inspection. Never point the harness at production.

Run the small smoke test first from the project root.

```sh
python3 benchmarks/compare.py git
python3 benchmarks/compare.py flow
```

Each command runs a 10-agent workload twice against 1,000 files. For the 100-agent experiment, run these sequentially on the same quiet machine.

```sh
mkdir -p results
for system in git git-bare flow; do
  python3 benchmarks/compare.py "$system" --agents 100 --files 100000 \
    --out "results/$system-queue.json"
  python3 benchmarks/compare.py "$system" --agents 100 --files 100000 \
    --submit-workers 0 --out "results/$system-race.json"
done
```

For the two extra paired trials in the results, repeat the queued workload against fresh fixtures. Reverse order on the second pass to reduce ordering effects.

```sh
mkdir -p results/paired
for trial in 1 2; do
  order="git flow"
  if test "$trial" -eq 2; then order="flow git"; fi
  for system in $order; do
    python3 benchmarks/compare.py "$system" --agents 100 --files 100000 \
      --out "results/paired/$system-$trial.json"
  done
done
```

The optional `git-bare` variant measures Git with no checkout. It creates one ref per agent using `git update-ref`, reads the assigned file with `git show`, and streams each changed path via a separate `git fast-import` invocation. It uses the same publication loop and checks as the worktree driver. It helps distinguish working-copy costs from the cost of individual Git commands.

To see how server submission and limited history reads scale with a longer branch, run the [history-depth benchmark](HISTORY.md). It uses one workspace and repeatedly publishes a one-file edit.

```sh
mkdir -p results
python3 benchmarks/history.py --depths 100 1000 2000 --window 100 --limit 20 --out results/history.json
```

For capacity probes on Flow alone, run this command.

```sh
python3 benchmarks/scale.py --out results/flow-scale.json
```

- The capacity probes save 10,000 sequential revisions, changing ten paths each time with a rotating pool of 256 distinct blobs. They compare selected historical trees against their expected values, then upload, save, read back and compare a deterministic 100 MiB binary byte for byte.
- Next, 100 workers create 1,000 additional workspaces referencing the large-file revision. All remain live. The probe verifies every head. With object storage metrics enabled it also checks that no additional object storage was allocated.
- Use `--history 10 --workspaces 10 --mib 1` for a quick trial. Leave Python assertions enabled. Any failed validation aborts the run.

## Measurement protocol

1. **Fixture.** Create one local bare Git repository or one Flow repository per invocation. Both load the same paths, each pointing to one of up to 1,000 distinct 128-byte text values. Each agent has a component with a single hot file under `src/` and the remaining files under `data/`. This layout lets Git's cone mode materialize exactly one file. The seed duration is recorded separately. Git streams the seed via one fast-import, Flow uploads distinct bodies with eight concurrent clients and saves the path map via API. Pass `--upload-workers 1` for sequential uploads. The seed duration includes uploads, also reported separately in `seed_upload_s`.
2. **Rounds.** Each round creates a new destination branch from the seed and a fresh set of workspaces. The first round starts without any task workspaces on this fixture. Later rounds revisit warm data, retaining previous workspaces and history. All rounds may benefit from seeding and existing system caches. No host page caches are flushed. A later round can be slower because the repository has more workspaces.
3. **Open and read.** All agents start together, request only the assigned file and compare it with known seed bytes. Git uses detached, linked worktrees with `--no-checkout`, then `sparse-checkout set --cone --sparse-index` followed by checkout. The harness serializes only registration (`git worktree add`) because competing creates on Git 2.56.1 observed partially written peer `commondir` files. This wait counts toward latency. Flow creates sparse workspace metadata and reads the same path directly by revision.
4. **Save.** All writers change their one file to a distinct 128-byte value and record a private revision. Git writes the working file and runs `git commit -am` and `git rev-parse HEAD`. Flow uploads bytes and saves a changeset referencing the returned hash. All Flow requests use the same benchmark principal, with a separate workspace per agent.
5. **Submit.** By default, a single coordinator integrates changes in assignment order. With `--submit-workers 0`, all agents race against the same target reference. Both sides use three-way merge and check the expected target before advancing it. Git runs `rev-parse`, `merge-tree --write-tree`, `commit-tree` with both parents, and `update-ref` with an expected previous value. Flow sends a submission with a stable retry key. Git may leave unreachable merge objects on failed ref updates. Flow serializes integration on the target branch row inside PostgreSQL. Git's racing mode repeats failed compare-and-swap attempts without an external coordinator. Retry counts cover client retries only. For a comparison of the two systems with equivalent queuing, use the default coordinator on both. Ten extra writers in the 100-agent workload edit the first agent's line, so there must be exactly 90 integrations and 10 conflicts. Change that mix with `--collisions`.
6. **Correctness.** Outside the timed phases, read every submitted revision (including rejected ones), verify the target's ancestry includes exactly the successful workspace heads, and compare all target and original paths and object IDs against expected manifests. A conflicting update must leave exactly one winner. These checks also run for the concurrent variant, where the winning edit can vary.

## Reading the results

The current Flow driver also simulates lost responses after each timed round. It resends every accepted submission with the same key, verifies each original outcome and checks that the branch head has not moved. See `verified_replays` in the [release verification run](results/flow-replays.json). Earlier reports predate this extra check. The simulated replays are excluded from latency, traffic, and client retry counts.

- Each phase reports elapsed seconds, operations per second, and per-operation median and nearest-rank p95 milliseconds. Latencies run from worker dispatch to completion. In the single-coordinator submit phase they exclude time in the queue. Phase totals include the slowest worker in each phase. The end-to-end rate divides successful integrations by the sum of the three elapsed times. Setup, measurements of disk usage, oracle checks and cleanup are outside those totals.
- `http_body_bytes` includes request and response payloads for the three measured phases, including errors. Headers, protocol overhead, PostgreSQL traffic and verification reads are excluded. Local Git needs no network. Flow includes loopback HTTP, server and database costs. Git includes CLI process launches and working files. These are comparisons of practical workflows. They do not isolate storage-engine speed.
- Git reports `du -sB1` on its temporary directory, including the object database, indexes, logs and worktrees. Pass `--temp-dir` to place this directory on the same filesystem as Flow. For Flow, set `FLOW_DATA` to the local server object directory. To include PostgreSQL, set `FLOW_BENCH_PG_CONTAINER`, `FLOW_BENCH_DB` and optionally `FLOW_BENCH_PG_USER` (default `postgres`) for an isolated database reachable through `docker exec`.
- Compare disk **deltas**. The PostgreSQL contribution uses `pg_database_size`, which excludes WAL and may reuse already allocated pages. The object store uses `du`. Missing keys mean the metric was unavailable. The absolute baseline includes prior database allocations. These numbers are approximate capacity indicators, particularly on small runs.
- Flow and Git have different persistence and network behavior. The Flow server and database are already running, while Git executes new processes. Git auto-GC, user hooks and signing are disabled for reproducibility. Expect results to change with storage, fanout, file size, workload locality, durability settings and client implementations. A persistent service with in-process Git bindings may perform differently.
