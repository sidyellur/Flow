# Local release-build results

This is a bounded test of sparse file edits by concurrent workers on one Linux VM. The clients ran sequentially against fresh repository fixtures. See [the protocol](README.md) and [machine-readable measurements](results/) for details, including latency percentiles, per-phase throughput, client retries, traffic and storage.

## Environment

- Linux x86-64, Debian 13, AMD EPYC 9V74, four CPUs of cgroup quota, 16 GiB memory limit, overlay filesystem.
- Python 3.12.14 benchmark driver, Git 2.56.1, local release build of Flow using HTTP over loopback, a 24-connection pool and PostgreSQL 17.12 in Docker. The server ran natively and connected over the Docker-published loopback port, adding Docker forwarding and possible proxy latency to database round trips. PostgreSQL reported `fsync=on` and `synchronous_commit=on`.
- Shared cloud VM. These are individual observations with possible scheduling noise. The first timed round starts with a newly seeded fixture. The second reuses its data and retains earlier workspaces. Neither is a guaranteed hardware-cold run.
- Both systems receive the same files and edits. The server and database are already running. Git uses new processes per command. Flow avoids a local checkout. Git bare provides a second reference that also avoids one.

## Where each system wins

On an existing 100,000-file fixture, **Flow used 31% less median elapsed time** across six rounds of 100 concurrent writers with a shared submission queue. Git imported the starting snapshot faster and finished sooner when the seed was included with the first round. Both systems handled intentional conflicts correctly. Performance varied markedly on this shared VM. These observations support Flow for this particular repeated, sparse workflow and do not establish a general speed advantage.

### One developer with a full checkout

**Git was faster for solo use.** In the [separate CLI test](results/solo.json), one person inspects, saves, and publishes a one-file change in a working directory of 1,000 files. Both clients verified every published edit and all 1,000 files after reopening. These are milliseconds across 30 edits, excluding setup. The Git remote lives on the local filesystem. Flow uses the local HTTP service and PostgreSQL.

| Operation | Flow median | Git median | Flow p95 | Git p95 |
| --- | ---: | ---: | ---: | ---: |
| Status | 12.5 | 4.6 | 17.6 | 9.2 |
| Save or commit | 20.1 | 8.8 | 31.8 | 12.2 |
| Submit or push | 15.8 | 18.8 | 22.7 | 21.4 |
| **Combined** | **49.8** | **32.5** | **72.1** | **41.8** |

The [first build](results/before/solo.json) took a median 108.8 ms. Its JSON parser read the local manifest one byte at a time. Reading the manifest in memory and buffering writes [reduced that to 59.1 ms](results/before/solo-buffered.json). The final run also streamed file hashes with an explicit size limit. Individual runs vary with host load. Flow still scans the whole selected working tree to detect changes, including before integration. These CLI changes do not affect the checkout-free multi-agent API measurements.

### Queued publication

Columns show medians across six rounds unless stated otherwise. Each phase median is calculated separately, so adding them need not give the median total. Each round integrated 90 edits and rejected ten conflicting writes. All source revisions, resulting manifests, and merge ancestry passed the checks for both tools.

| Metric | Flow API | Git sparse worktrees |
| --- | ---: | ---: |
| Open workspaces and read assigned files | 0.302 s | 0.578 s |
| Save 100 changes | 0.178 s | 0.272 s |
| Submit 100 changes in order | 0.717 s | 0.744 s |
| **Total across those phases** | **1.234 s** | **1.786 s** |
| Observed range | 0.791–1.855 s | 1.247–2.013 s |
| Timed workload disk growth | 2.11 MiB | 10.74 MiB |
| Payload over HTTP per round | 122,210 bytes | 0 bytes |
| Seed only, three fixtures | 1.730 s | 0.724 s |
| Seed + first round, three fixtures | 2.750 s | 2.473 s |

The [initial Flow](results/flow-queue.json) and [initial Git](results/git-queue.json) observations were taken at different times. We followed those with [two interleaved trials](results/paired/) using fresh fixtures in opposite orders. Among just the four interleaved rounds the median total was 0.980 s for Flow and 1.655 s for Git. The table below gives each observation in seconds.

| Trial | Flow first | Flow warm | Git first | Git warm |
| --- | ---: | ---: | ---: | ---: |
| Initial | 1.855 | 1.813 | 1.771 | 2.013 |
| Git then Flow | 0.791 | 0.825 | 1.247 | 1.510 |
| Flow then Git | 1.134 | 1.334 | 1.800 | 1.837 |

[Checkout-free Git](results/git-bare-queue.json) completed the same queued workflow in 1.704 / 2.083 seconds, opening refs and reading files in 0.200 / 0.280 seconds and adding 4.14 / 3.27 MiB overall. This two-run control suggests that skipping a worktree can also be useful for Git clients.

**Storage caveat.** `seed_disk_bytes` is the size of the entire installation after seeding. Flow's running server already held previous fixtures and a 100 MiB capacity test. Comparing that cumulative number with a fresh temporary Git directory would be misleading. Use the per-round deltas above. Those count Flow object files and PostgreSQL database growth, exclude WAL and Docker runtime costs, and may reflect free database pages reused by later trials.

### Simultaneous submissions

Here all agents submit at once. Flow serializes integration on a PostgreSQL row per target branch. Both Git drivers use optimistic updates and retry when the expected head moves. Git's client work includes rebuilding stale merges and writing disposable objects. Queueing Git externally, as in the preceding comparison, removes most of this overhead.

| System | Round 1 | Round 2 | Client retries by round |
| --- | ---: | ---: | ---: |
| [Flow](results/flow-race.json) | 0.990 s | 1.377 s | 0 / 0 |
| [Git sparse worktrees](results/git-race.json) | 8.828 s | 8.302 s | 2,103 / 1,980 |
| [Git bare](results/git-bare-race.json) | 5.842 s | 7.195 s | 1,741 / 1,893 |

Each race again produced exactly 90 integrations and ten intended conflicts. These results measure the impact of the coordination strategy. They cannot be generalized to a Git service that already queues merges.

We repeated the simultaneous Flow workload after adding named human credentials and a [lost-response check](results/flow-replays.json). The two later rounds took 1.932 and 2.156 seconds. Each still had 90 integrations and ten conflicts. Replaying all 180 accepted submissions after the timed phases returned the original results and left both branch heads unchanged. This separate verification pass used the same server data after additional workloads. It had no paired Git run.

## Before and after

The [earlier build](results/before/) was slower than both queued Git drivers in the initial 100-agent comparison. Flow took 2.110 and 2.318 seconds, Git worktrees 1.771 and 2.013 seconds, and Git bare 1.704 and 2.083 seconds. We then added support for directly reusing disjoint subtrees and reduced database round trips. The new initial Flow rounds took 1.855 and 1.813 seconds. Submission alone went from 1.513 / 1.539 seconds to 0.925 / 0.943 seconds. That change merits more testing on shared files, because most edits here touch distinct top-level directories.

The new fixture loader also sends up to eight Flow seed uploads in parallel, outside the timed phases. Earlier uploads were sequential. The seed still includes 1,000 individual uploads and a path map. Git builds its starting state with one fast-import. Changing workloads, concurrent system activity and PostgreSQL allocation across runs mean the before-and-after comparison does not isolate a single causal optimization.

## Small workloads

With 10 agents editing a 1,000-file repository, Git worktrees took 0.399 and 0.165 seconds, Git bare 0.111 and 0.108 seconds, and Flow 0.179 and 0.113 seconds. Each round had nine integrations and one intended conflict. Git bare finished first in both observations. The sample is too small to distinguish minor differences reliably.

## Separate Flow capacity checks

The [capacity run](results/flow-scale.json) measured workspace saves and reads independently of branch publication. Builds and regression tests shared CPU during this supplemental run. The [earlier release run](results/before/flow-scale.json) also passed.

- 10,000 sequential saves with ten changed files each, 100,000 file edits, took 64.41 s across save requests. Median 3.10 ms, p95 23.05 ms. First, middle and final file manifests matched.
- A 100 MiB binary took 1.94 s to upload and save, then 0.42 s to fetch and verify byte for byte.
- 100 workers opened 1,000 additional workspaces at that revision in 0.35 s. They referenced identical content without growing the object store. Database size grew by 352 KiB.
