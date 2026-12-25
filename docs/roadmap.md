# Scope and next experiments

[V1 tracking issue](https://github.com/sidyellur/Flow/issues/1) · [Measurements](../benchmarks/README.md)

## Filesystem monitoring in 0.4.0

An [optional local watcher](monitor.md) narrows inspections and saves to changed paths on Linux. Local saves also batch durable writes. The [everyday benchmark](../benchmarks/MONITOR.md) compares both tools with and without filesystem monitoring.

## Incremental saves and storage in 0.3.0

Linux saves can reuse verified file metadata. Large saves write packs directly and `flow pack` compacts a local project on demand. See [storage and compatibility](local.md#compact-a-local-project) and the [Git comparison](../benchmarks/OFFLINE.md).

## Local mode and Git exchange in 0.2.0

[Standalone projects](local.md) now have offline history, safe executable and symlink handling, a file index for Linux inspection, Git branch history exchange, operation history, and backups. Shared server connections transfer regular file snapshots explicitly. See [local benchmarks](../benchmarks/OFFLINE.md) for import, file inspection, save and storage costs.

## V1 server

The release covers online versioning of regular files, sparse workspaces, CLI and checkout-free HTTP access, deterministic integration, review policy, replay protection, and self-hosted recovery. See [deployment limits](architecture.md#deployment-limits). Before adoption, run two isolated clients on a copy of a real project, exercise conflicting changes and undo, and restore your backup on a second installation. Compare a pinned tree to the original files. Keep an independent history throughout the trial.

## Next reliability and performance work

- Reduce cold ingestion and checkout round trips further, for example by sending many files in one request. Compare against a repository with a high fraction of unique blobs, on a slower network, and with very wide directories.
- Test behavior under disk exhaustion, long-lived deployments and large graphs. Measure high-percentile latency while another branch receives a large merge.
- Measure scan costs for deep directory trees, long histories and the cost of full backups. Extend file modes and symlink support beyond local Unix repositories.
- Add scoped quotas, rate limits, workspace expiration and early overlap notifications. Preserve history and provide an explicit grace period for recovery.

## Later experiments

Explore dependency-aware coordination, semantic conflict evidence, tracked intent, parallel alternatives and a dashboard of exceptional decisions. Any model should be optional. Keep the history and integration guarantees independent of it. Continuous Git remote integration, distributed storage and custom filesystems require separate design work.
