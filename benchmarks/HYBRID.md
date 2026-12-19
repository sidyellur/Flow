# Hybrid checkout comparison across ten users

We tested scripted CLI clients sharing one integration branch on one Linux host. Each agent has a separate working copy, a local history and its own server workspace or remote Git branch. This measures version control work without model inference, builds or tests.

## Results

At 1,000 agents, Flow finished independent changes in **13.75 s** versus Git’s **26.73 s**. With five contested files, all 1,000 changes landed in **17.65 s** versus **31.39 s**. Git finished first on the smallest independent run and spent less time on the dedicated recovery phase at three of four sizes.

All 16 [final runs](results/hybrid/) passed content and ancestry checks. These are single-host measurements of this specific workflow. The harness offered up to 1,000 jobs at once with 48 active CLI operations, and tested 1,000 simultaneous connections separately. For everyday saves and long histories see [the separate comparisons](HYBRID-SOLO.md).

### Independent additions

Times are in seconds. Paired values show Flow / Git. The total sums save, replication and integration. Opening is reported separately and excluded. A ratio above 1 means the Flow run finished sooner.

| Agents | Open | Save | Checkpoint / push | Integrate | Flow total | Git total | Git ÷ Flow |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 100 | 0.280 / 0.201 | 0.089 / 0.124 | 0.506 / 0.481 | 0.823 / 0.648 | 1.419 | 1.253 | 0.88× |
| 250 | 0.481 / 0.362 | 0.269 / 0.529 | 0.819 / 1.343 | 1.886 / 2.005 | 2.974 | 3.877 | 1.30× |
| 500 | 1.015 / 0.850 | 0.538 / 0.671 | 1.758 / 3.521 | 4.084 / 5.378 | 6.381 | 9.570 | 1.50× |
| 1,000 | 2.274 / 2.452 | 1.018 / 1.808 | 3.370 / 8.052 | 9.360 / 16.865 | 13.748 | 26.725 | 1.94× |

At 1,000 agents the following completion times include waiting for a worker or for main to advance. Each phase starts a new clock.

| Phase | Flow p50 / p95 (s) | Git p50 / p95 (s) |
| --- | ---: | ---: |
| save | 0.598 / 0.977 | 0.897 / 1.771 |
| replicate | 1.838 / 3.271 | 3.872 / 7.777 |
| integrate | 4.098 / 8.792 | 6.649 / 15.634 |

### Five contested files

Both tools accepted the same number of initial edits, rejected the same number of overlapping edits and landed every rejected change on its second attempt. The five shared files each received two, five, ten or twenty competing appends depending on scale. All other files were independent. The JSON records the attempt count for every rejected agent. Every remaining agent made one attempt.

| Agents | Landed first try | Conflicts | Mean attempts per change | First pass Flow / Git (s) | Flow resolved (s) | Git resolved (s) |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 100 | 95 | 5 | 1.050 | 1.295 / 1.643 | 1.402 | 1.736 |
| 250 | 230 | 20 | 1.080 | 2.956 / 4.380 | 3.360 | 4.818 |
| 500 | 455 | 45 | 1.090 | 5.531 / 10.858 | 6.783 | 12.005 |
| 1,000 | 905 | 95 | 1.095 | 14.570 / 28.456 | 17.649 | 31.391 |

**Time from first rejection to integration** includes only changes that were initially rejected. At 1,000 agents, Flow completed the initial round sooner. The median wait after rejection was 5.78 s shorter. The dedicated retry phase itself took 0.14 s longer in Flow.

| Agents | Flow p50 / p95 (s) | Git p50 / p95 (s) | Recovery Flow / Git (s) | Recovery share Flow / Git (%) |
| ---: | ---: | ---: | ---: | ---: |
| 100 | 0.144 / 0.220 | 0.243 / 0.424 | 0.106 / 0.093 | 7.60 / 5.37 |
| 250 | 0.965 / 1.325 | 1.358 / 1.963 | 0.403 / 0.439 | 12.00 / 9.11 |
| 500 | 2.327 / 3.021 | 4.060 / 5.537 | 1.253 / 1.148 | 18.47 / 9.56 |
| 1,000 | 7.488 / 9.681 | 13.271 / 17.701 | 3.078 / 2.935 | 17.44 / 9.35 |

All initial submissions complete before retries begin. An external FIFO queue per shared file admits one retry at a time, for up to five parallel recoveries. Each retry opens a fresh sparse workspace at the current target, appends only the rejected agent’s line, saves, replicates and submits. Another rejection would repeat the cycle. Flow uses a new delegated workspace on the same agent token. Git uses a shared-object, single-branch clone of the bare remote with sparse checkout of the one file and a fresh push ref. Git integration still uses one queue. Both tools benefit from this external coordination. This workload tests a known mechanical resolution rule. It cannot tell us which version of incompatible business logic should win.

The rejection clock starts when the first submit returns a path-matched conflict and stops when a successful retry returns. It includes the remaining initial submissions and time waiting for the path queue. We pause that clock during initial verification and disk measurement. Recovery share divides the wall time of the dedicated retry phase by the resolved total. Individual waits can exceed the recovery phase duration. After recovery, the driver verifies the exact final contents of every file, including the original bytes and each intended addition exactly once. It checks all successful and rejected revision IDs against the final ancestry.

### Advisory activity

| Connections | Paired p50 / p95 (ms) | One shared path p50 / p95 (ms) | Pending after dispatch, paired / shared |
| ---: | ---: | ---: | ---: |
| 100 | 75 / 108 | 88 / 126 | 100 / 100 |
| 250 | 131 / 226 | 154 / 290 | 250 / 250 |
| 500 | 253 / 439 | 570 / 831 | 500 / 497 |
| 1,000 | 522 / 971 | 780 / 1437 | 991 / 989 |

These separate Flow-only capacity tests pre-open one authenticated connection per agent and send all activity announcements before reading any responses. Each agent announces its own path plus an overlapping line range on a second path. In the paired case, every agent has one peer from a different owner. In the shared case, everybody announces the same second path. We verify every actor, owner and overlap against the final listing, including the cap of 16 peers and the truncation indicator. Completion times start at the first send. Pending counts are sockets without a readable response at the end of dispatch. The bursts are excluded from the CLI totals.

### Storage

These figures cover the independent workload. Each value shows Flow / Git. At 1,000 agents, Flow used less space for the client checkouts and each checkpoint. Its shared storage grew more overall, driven by integration.

| Agents | Final checkouts (MiB) | Growth per checkpoint / push (KiB) | Shared growth through integration (MiB) |
| ---: | ---: | ---: | ---: |
| 100 | 4.30 / 14.45 | 15.16 / 24.96 | 2.08 / 3.36 |
| 250 | 10.74 / 36.13 | 8.99 / 20.78 | 4.94 / 7.36 |
| 500 | 21.48 / 72.27 | 8.34 / 18.54 | 14.07 / 14.90 |
| 1,000 | 42.97 / 144.53 | 7.18 / 17.77 | 44.51 / 34.88 |

Checkout and bare-repository figures use allocated blocks from `du -sB1`. These include working files and repository metadata. Flow server growth adds object-directory allocation and PostgreSQL database size deltas. Database size excludes WAL and can reuse previously allocated space. Per-checkpoint storage divides server growth during the replication phase by the number of agents. End-of-integration growth starts after provisioning and includes workspace creation, replication and integration. These estimates depend on filesystem allocation and database state.

## What changed during testing

The [first pass](results/hybrid/baseline/) exposed expensive ancestry walks on main and unstable query plans on new repositories. At 1,000 agents integration alone took 16.77 s. At 500 agents the paired advisory burst had a 12.36 s p95. These were exploratory runs, including some overlapping test activity on the same host.

The [intermediate run](results/hybrid/interim/) used indexed ancestry checks and bounded candidate lists. It still saw 12.37 s p95 on paired activity at 500 and 15.56 s p95 for a single shared path at 250. We deferred the 1,000-connection advisory test on that build. Earlier contention runs measured competing replacements through the first submission round. The final contention test uses appends so all independent intentions can be retained and verified after recovery. During validation we also saw unexpectedly slow reads of two-component paths, outside the timed workflow. On one path in the 1,000-agent contested repository, PostgreSQL's custom plan estimated two tree rows and scanned 881. Before the planner had representative statistics, it filtered by directory hash only after selecting all tree rows for this repository. The original plan took 483 ms for this example. A lateral subquery that used the unique repository and hash key took 0.45 ms. The generic plans both took under a millisecond. These individual plans are diagnostic samples.

The final run used indexed lookups for workspace and owner identities, and for each directory on a path. Comparing the exploratory runs alone does not isolate the effect of any one change. The earlier drivers also used slightly different command options and validation.

## What was measured

The driver creates a fresh repository for each tool, size and workload. All clients start on the same revision. Ten simulated owners get an equal share of the agents. Flow registers ten human writers who delegate distinct credentials. Git uses ten branch namespaces and matching author emails under a single OS account. Git has no equivalent access-control checks here.

- In the independent workload each agent adds a different 512-byte text file under a new top-level directory. The initial tree is empty.
- In the contention workload there are five existing 512-byte files. One agent in each group of ten adds a unique 512-byte line at the end of one of those files, starting from the same base. The remaining agents make independent additions. The driver rotates writers across owners and distributes competing edits evenly across the five files.
- All jobs for each initial phase are submitted before the release barrier opens. A pool of 48 workers limits concurrent CLI operations. The integration branch has one writer at a time. Git gets a serial driver queue to avoid stale updates and retry storms. Flow accepts up to 48 concurrent submit clients and serializes updates in PostgreSQL. The observed peak counts overlapping jobs, including their subprocesses' startup and wait times. The 1,000-agent case has 1,000 live checkouts. Only the separate HTTP test uses 1,000 open connections.
- Each client opens a hybrid checkout or runs a local Git clone with hardlinks disabled. An edit is written outside the timer. Local save uses `flow save` or `git add` and `git commit`. Replication uses `flow checkpoint` or a local Git push to a distinct ref in one bare repository. Integration uses `flow submit --server` or a Git fast-forward followed by `merge-tree`, `commit-tree` with two parents and conditional `update-ref` for subsequent merges. The Git driver already knows the pushed commit IDs when integration starts.
- Timings include CLI process startup. The first-pass total sums save, replication and integration wall times. The resolved total adds recovery. Provisioning, initial opening and edits, disk measurement, correctness checks, advisory activity and cleanup are separate. A phase's service time starts when a worker begins a job. Completion time starts when the barrier opens, so it includes queueing. The JSON files report nearest-rank p50, p95 and maximum for both measurements.
- Before integration the driver checks all checkpoint bytes and that main is unchanged. Afterward it checks each path, winning bytes, agent attribution, each initial Flow checkpoint’s local ID and delegated human owner, inclusion of every successful revision and exclusion of every conflicting revision from main. It also re-reads losing versions from history and runs Git fsck. Only explicit path-matched conflicts are counted as expected outcomes. Failed checks abort the run.

We recorded one final pass per cell, with ascending sizes in each workload. The Git runs preceded the final Flow runs. Clients ran on Linux x86-64 with a four-CPU quota, a 16 GiB memory limit, Python 3.12.14 and Git 2.56.1. Both sets of checkouts lived on tmpfs. The bare Git repository and Flow objects used the host overlay filesystem. Flow ran a release server on loopback with PostgreSQL 17.12 in Docker, a 24-connection pool, fsync and synchronous commit enabled. Git used local filesystem transport with system and user configuration, auto-GC and automatic maintenance disabled. Caches were left warm. The timings depend on process costs, the storage backend, prior database allocation and query planning. They do not cover multi-host networks, large repositories, sustained repeated edits, concurrent builds or power-loss durability.

## Reproduce

Use a disposable Flow deployment, including a separate test database and object directory. Set `FLOW_URL` and the administrator `FLOW_TOKEN` for the trusted server. It retains the generated repositories. For server storage measurements set `FLOW_DATA` to the object directory and `FLOW_BENCH_PG_CONTAINER`, `FLOW_BENCH_DB` and optionally `FLOW_BENCH_PG_USER` for the local Docker container. Ensure both client and server can open more than 1,000 files. Run these commands from the repository root with an already running release server.

```sh
set -eu
export FLOW_BIN="$PWD/target/release/flow"
mkdir -p results
for system in git flow; do
  for n in 100 250 500 1000; do
    set --
    if test "$system" = flow; then set -- --with-activity; fi
    python3 benchmarks/hybrid.py "$system" --agents "$n" --temp-dir /dev/shm \
      --remote-dir . "$@" --out "results/$system-$n-clean.json"
    python3 benchmarks/hybrid.py "$system" --agents "$n" --temp-dir /dev/shm \
      --remote-dir . --collisions --out "results/$system-$n-contested.json"
  done
done
python3 benchmarks/hybrid_report.py results
```

Run `python3 benchmarks/hybrid_report.py` without a directory to validate the published runs and print paired measurements as CSV. Use `python3 benchmarks/hybrid.py flow --agents 1000 --activity-only` for a separate advisory load test on fresh workspaces.
