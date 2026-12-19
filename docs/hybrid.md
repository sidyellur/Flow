# Working offline with a team

Use a **hybrid checkout** when your tools edit files, compile code or run tests. Give each concurrent writer its own directory and server workspace. For an agent that already knows which bytes to change, prefer the [HTTP API](protocol.md) to avoid creating a directory or downloading unrelated files. Existing direct server checkouts continue to save online. Plain `flow init` remains offline.

## One task from start to finish

Provision [one credential per actor](coordination.md). Set `FLOW_URL` to the trusted deployment and supply the writer's credential through `FLOW_TOKEN`. Use TLS beyond loopback. These examples assume an existing repository named `shop`. Choose unique workspace names within the repository.

```sh
flow open shop refund-work --hybrid --workspace ana-refunds --task "Check refunds"
cd refund-work
flow monitor start                 # optional Linux filesystem notifications
flow replicate start --activity    # optional checkpoints and task announcements
# Edit files and run the project tests.
flow status
flow save "Check the refund amount"
flow replicate status
flow activity
flow checkpoint                    # wait for an explicit checkpoint now
flow submit --server               # request integration or review
flow sync --server                 # bring the shared result back into this checkout
flow replicate stop
```

To adopt an existing clean local workspace use `flow connect shop --hybrid --workspace ana-refunds`. Use matching snapshots or an empty side. Adding `--create` creates a new repository with the bootstrap credential. To narrow a new checkout, add repeated `--sparse PATH` arguments to `open`. Use `flow disconnect` to remove the link after stopping replication. Server records and local history survive disconnection.

Local `status`, `diff`, `history`, `save`, `pack`, and inspection of cached conflicts work offline. The ordinary `submit` and `sync` commands still operate on **local** branches. Only one active local workspace is linked at a time. Switching away suspends replication for the linked workspace. Check the workspace name before sharing.

## What has been shared?

`flow --json status` includes a `replication` object for a hybrid checkout. Its state is the last local observation. It can lag remote changes, especially review approvals or another machine's activity. Unsaved edits appear separately under `local_changes`.

| State | What it means | Next action |
| --- | --- | --- |
| `saved` | The linked workspace has a local snapshot awaiting replication. | Run `flow checkpoint` or wait for the worker. |
| `synced` | The snapshot is in the server workspace. It may still need review. | Run `flow submit --server` to request publication. |
| `integrated` | Flow last observed the checkpoint included in the shared branch. Other work may since have landed. | Use `flow sync --server` with clean files to refresh. |

A checkpoint sends the changes from the last paired snapshot to the saved tip. It batches intermediate edits. A file created and then removed between checkpoints stays local. The latest save message and task can be visible. Every repository reader can inspect uploaded content, including unintegrated work. Review policy applies at integration. Use a different repository for confidential work.

The server assigns an immutable UUID and records the submitted local content ID, task, server base, workspace and authenticated authorship with each new checkpoint revision. Treat the client-supplied local ID as provenance. The server verifies content and computes the resulting tree itself. The local link records the paired IDs and any pending request. A retry after a lost response reuses the same request key and reconciles the receipt before sending newer work. Identical snapshots need no new revision. The server has no copy of the private operation journal or the full local revision graph. Keep [verified backups](recovery.md) for full recovery.

## Replication, activity and failures

- With the worker off, choose when to share. `flow save --replicate "message"` saves first. If replication fails, keep the saved revision and retry with `flow checkpoint`.
- `flow replicate start` runs one worker with the launching credential. The default interval is five seconds. Set `--interval 1` through `--interval 60` to tune it. The worker never submits, syncs incoming files, stages unsaved bytes or changes your working files. It releases the checkout lock for network requests. `flow replicate status` reports its latest attempt without network access. Stop and restart it after rotating credentials or restarting the machine. An in-flight request can finish after a stop request. Wait for stopped status before disconnecting.
- `--activity` also advertises the task and up to 128 edited path names (8 KiB total), **including names of unsaved files**. Automatic announcements use whole files. Use [manual announcements](coordination.md) for precise base-relative lines. Announcements expire if the worker stops. Warnings can miss unannounced work, unsent paths, stale state and dependencies across files. The server rechecks actual revisions when merging.
- Linux monitor limits are shared across processes. Monitor startup can fail on a dense host. Keep working with ordinary scans or use sparse checkouts. Use `flow status --verify` and `flow save --verify "message"` to bypass cached change detection.

## Recover and handle contention

Stop the previous worker if possible. On another machine with the same authorized credential, run the following from an empty parent directory.

```sh
flow open shop recovered --hybrid --workspace ana-refunds --resume
cd recovered
flow status
```

Use the original branch with `--branch` for a non-default target. Omit `--sparse` to reuse the original selection. Recovery creates fresh local history from the latest server workspace snapshot. A task recorded on that revision is restored unless overridden. Two copies can save offline independently. The server checks the expected head under lock, so only the first competing write advances the workspace. Preserve local edits, run `flow sync --server` on a clean checkout, inspect the result, then retry the checkpoint. Avoid alternating writers on one workspace.

When the server rejects a merge, both sides remain recoverable. Inspect `flow conflicts` and `flow conflicts --path PATH --side ours` (also `theirs` and `base`). Open a new hybrid workspace on the current target, reapply the intended edits, test, save and submit. Flow does not execute repository code, reserve queue positions or determine whether a clean merge passes tests. Use review and external testing for that decision.

## Upgrades and storage

Back up PostgreSQL and the object directory together before upgrading. Start the 0.5 server to apply embedded migrations. Upgrade clients before introducing executable bits or symlinks. A direct server checkout keeps its legacy manifest and online commands. To adopt hybrid mode, save pending edits first and resume the existing server workspace into another directory. Existing `flow connect` links keep their [explicit exchange behavior](local.md#connect-one-workspace-to-a-shared-flow-server).

Monitor database and object-store growth. Heartbeat expiry hides stale activity. It does not remove saved checkpoints. Removing a workspace removes its pointer and activity while leaving revisions and objects available. The server has no automatic object collection or per-user storage quotas. See the [multi-user measurements](../benchmarks/HYBRID.md) before sizing a deployment.

The direct server CLI adapter is in maintenance mode. New capabilities go into the local engine. Retire the adapter once equivalent sparse checkout, review policy and blocked-path acceptance cases pass through hybrid mode and the retirement release includes a migration guide for existing checkouts.
