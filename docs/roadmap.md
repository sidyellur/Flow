# Scope and next experiments

[V1 tracking issue](https://github.com/sidyellur/Flow/issues/1) · [Measurements](../benchmarks/README.md)

## V1 release candidate

The release covers online versioning of regular files, sparse workspaces, CLI and checkout-free HTTP access, deterministic integration, review policy, replay protection, and self-hosted recovery. See [deployment limits](architecture.md#deployment-limits). Before adoption, run two isolated clients on a copy of a real project, exercise conflicting changes and undo, and restore your backup on a second installation. Compare a pinned tree to the original files. Keep an independent history throughout the trial.

## Next reliability and performance work

- Reduce cold ingestion and checkout round trips. Compare against a repository with a high fraction of unique blobs, on a slower network, and with very wide directories.
- Test behavior under disk exhaustion, long-lived deployments and large graphs. Measure high-percentile latency while another branch receives a large merge.
- Establish an explicit file-mode and symlink policy and test cross-platform working trees before relying on Flow for packaging projects.
- Add scoped quotas, rate limits, workspace expiration and early overlap notifications. Preserve history and provide an explicit grace period for recovery.

## Later experiments

Explore dependency-aware coordination, semantic conflict evidence, tracked intent, parallel alternatives and a dashboard of exceptional decisions. Any model should be optional. Keep the history and integration guarantees independent of it. Git interoperability, offline operation, distributed storage and custom filesystems require separate design work.
