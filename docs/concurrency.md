# Concurrent saves and integration

## What can proceed independently?

A workspace is a pointer with an owner and optional sparse path list. Two users can start from the same revision without copying any blobs. Saving in workspace A locks A's row, checks its expected head, and writes only that revision and the associated index updates. Workspace B can save during this transaction. Repository-wide reconstruction takes an exclusive maintenance lock and waits for in-flight changes to finish.

A checkout uses a local command lock. Keep one writer per working directory. The CLI stages incoming files locally, checks their hashes, verifies cleanliness before replacement, and retains recovery files if installation fails partway through. This is a recovery mechanism for local filesystem operations. Only server metadata uses a database transaction.

## Integration algorithm

1. Validate the actor and retry key, lock the source workspace, and compare its head with the expected revision.
2. Hold a shared lock on the active policy. Queue integrations on the destination branch row using PostgreSQL row locking. Check an optional pinned target after acquiring the lock. Branch reads, independent saves and submissions to unrelated branches can continue.
3. Check whether either head descends from the other. The server checks up to 32 recent first-parent steps from each head, inspecting both parent IDs at each step. If that search is inconclusive it traverses the full graph to find maximal common ancestors. An already integrated source needs no new revision. A descendant can fast-forward unless a separate review candidate is required.
4. Compare immutable directory trees by hash. When the target has not changed any of the affected top-level entries, reuse the incoming subtrees directly. Otherwise inspect only paths on the destination that can collide, including ancestors and descendants. Preserve all unrelated edits. Merge compatible text changes. Return structured conflicts for incompatible input without advancing the target.
5. Evaluate the exact resulting change against blocked path rules. Validation here covers declared policies and structural checks. It cannot establish that the program is correct. The server runs no project scripts.
6. For immediate integration, compare and swap the branch head and commit the receipt in the same transaction. A queued, unpinned submission sees the latest committed target upon acquiring the row. This avoids a client fetch/rebase loop. If pinned, a mismatch fails with `stale_head`.
7. With review enabled, persist the immutable candidate, requester and exact target head. Release the locks before waiting for a reviewer. An administrator approves a specific candidate. Approval rechecks current policy and atomically checks the recorded target. A stale candidate must be resubmitted with a fresh key. Replaying a successful approval never rewinds later history.

A merge revision records the destination first and the incoming head second. Sync uses the same merge rules with the workspace as destination. A successful submission leaves the workspace pointing to its own saved revision. Use `flow sync` to incorporate the branch result.

If two workspaces merge the same revisions in opposite orders, their new heads can have several equally valid merge bases. When the complete trees are identical, sync and submit join the two histories with a two-parent revision and no file changes. When the trees differ, Flow returns `ambiguous_base` and leaves both heads intact.

## Failure and contention

- Save, sync, and submit keys are unique per repository and actor. A canonical serialization of the operation, parameters and sorted patch is fingerprinted. The first request claims the receipt in the same transaction as its writes. Concurrent replays either observe the committed outcome or proceed after a rollback. Different content under a used key fails.
- If a response is lost, retry the identical request. A receipt reports the original outcome, even if another writer subsequently advances the branch. A new submission after review or changes requires a new key.
- A failed metadata transaction can leave an unused durable blob. See [cleanup](data-model.md#rebuilding-and-cleanup). No speculative merge or partial changeset becomes reachable from the target.
- Conflict detection is structural. Two non-overlapping edits can still break behavior together. Validate deployed software independently.
- The hot path for one shared branch is intentionally serialized. Queueing reduces failed work under contention but a slow merge can hold up other submissions. See the [experiment](../benchmarks/README.md) for per-operation timings and limitations.
