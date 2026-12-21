# Local projects

A local project holds its history in `.flow/`. It needs only the CLI, enough free space for the saved history, and a case-sensitive filesystem. Linux x86-64 is the primary platform. The macOS CLI on Apple silicon is experimental. Only Linux supports `flow monitor`. Use one writer per directory. Commands take a nonblocking lock. A second Flow process that needs the lock exits with retry guidance. Avoid editing the same files with other programs during a checkout.

## Choose a working directory

Flow must be able to store both `A.txt` and `a.txt`. On macOS, ordinary APFS is typically case-insensitive. Use Disk Utility to add a new **APFS (Case-sensitive)** volume or create a disk image with that format. Mount it and work inside it, for example with `cd /Volumes/FlowWork`. The CLI itself can live on your normal startup volume.

Before creating a project or checkout, `flow init`, `flow open` (including `--hybrid`) and `flow import` test the destination with a temporary file. If a different capitalization resolves to the same name, Flow removes the probe and stops before recording history or contacting the server. Git export and backup recovery also require a case-sensitive destination.

For an existing local project on an unsuitable volume, keep the original intact. Copy any unsaved work separately, then use [backup and recovery](recovery.md) to restore saved history to a new directory on a case-sensitive volume. Check the restored project with `flow doctor`.

## Record the first change

Run `flow init` in a new or existing directory. It creates the local store and an empty revision, with a workspace named `default` targeting the local branch `main`. It leaves existing files untouched. To bring in Git commits, use [Git import](git.md) instead. A repository name after `init` selects the separate server workflow.

```sh
mkdir notes
cd notes
flow init
printf 'A first draft\n' > draft.txt
flow status
flow diff
flow save 'Start the draft'
flow submit
flow history
```

`save` records all additions, modifications and deletions in the current workspace. Check the status before saving. Start with a literal path per line in `.flowignore` to exclude new generated files. Git ignore rules do not apply. New `.env` and `.env.*` files other than `.env.example` are skipped. Previously tracked files remain tracked. A save does not require a staging area. Set `FLOW_AUTHOR` to a name or a Git-style name and email to override the local username. Local authorship is a label, without identity verification.

`submit` integrates the current saved revision into its local target branch. It leaves any other workspace unchanged. Both operations work with no network, and a saved revision is safe to inspect or reopen before submission. Use `flow show HEAD draft.txt` for the current saved version or supply a complete revision ID or branch name.

## Split a task and integrate

```sh
flow start "Edit the title"
printf 'Release notes\n' > draft.txt
flow save 'Give the document a title'
flow submit
flow switch default
flow sync
```

A workspace names one saved head. Switching replaces clean tracked files in the same directory. A new task inherits unsubmitted work unless a branch is specified. Once the work is integrated a new task starts at the target. Use `flow branch trial` followed by `flow start "Run a trial" --branch trial` for an independent branch. Use `flow merge trial` in your original workspace to integrate the trial locally before submitting.

Flow reconciles both sides against a common revision. If several merge bases are possible and both trees have identical contents and modes, Flow joins their histories directly. Different trees in that situation produce an `ambiguous_base` error. It keeps both parents when the histories have diverged. Incompatible changes stop the operation. Run `flow conflicts`, then inspect `flow conflicts --path draft.txt --side ours` and `--side theirs`. Start from the target with `flow start "Resolve title" --branch main`. Reapply the intended changes there, save, and submit. The old workspace and its revisions remain available.

`flow undo` records a compensating save relative to the first parent. `flow restore REV` loads the specified tree into clean working files for inspection and a later save. Both require a clean directory. For damaged metadata, deleted workspaces, and independent backups, follow the [recovery guide](recovery.md).

## Connect one workspace to a shared Flow server

The link exchanges snapshots. Local history, operation logs and other workspaces stay local. Configure the trusted server URL and a token with repository write access in the environment. Keep remote credentials out of the project. For a new server project use `flow connect notes --create` with bootstrap privileges. For an existing project use the following sequence from a clean local workspace.

```sh
flow connect notes --branch main
flow sync --server
# Edit and test files here
flow save 'Update the introduction'
flow submit --server
flow disconnect
```

- One side must initially be empty or both saved trees must match. For an empty local project, pull the server snapshot before publishing. The link applies to the workspace active at connection time. Switch back to it for remote operations.
- Plain `save`, `submit`, `status` and `sync` keep working offline. The two commands with `--server` require network access. Local branch integration and server publication are distinct. Run plain `flow submit` if the local target should also advance.
- A pull verifies the server content and merges the incoming snapshot against the previous shared snapshot. A changed tree becomes a local revision. Overlaps that cannot merge safely leave saved work intact. Use `flow conflicts` to inspect both sides. For a manual resolution, save a version matching the server at the conflicting paths, pull again, then reapply the chosen edits from the earlier revision.
- Publishing saves the difference in a server workspace and requests integration against the exact last synchronized branch head. A stale target requires another pull. Review gates and blocked paths still apply. Administrators review from an ordinary server checkout. After approval, pull again. Each distinct proposal retains a server workspace for retries and inspection, including rejected changes. Administrators can remove these when no longer needed.
- Flow 0.5 servers preserve executable bits and safe relative symlinks. See [hybrid mode](hybrid.md) for resumable checkpoints and background replication. Server visibility applies as soon as data is uploaded, before integration.
- The link stores the server address, branch, workspace and synchronization information locally. Tokens are read from the environment. Disconnecting removes only this link. Backups omit it, so a restored copy starts offline.

## Verify every file

Ordinary Linux scans can miss a write through a shared memory map if it generates neither a timestamp change nor a filesystem notification. Finish writes first. For a full content check, run `flow status --verify` or `flow diff --verify`. To include all such edits in a revision, use `flow save --verify "message"` even if an ordinary status reported no edits. Each flag applies to that one command. Use `FLOW_NO_MONITOR=1` to force full reads throughout a session. A failed checkout that detects local edits also invalidates scan hints so that a subsequent save can see them.

## Monitor local edits

`flow monitor start` enables optional Linux change tracking. Use `flow monitor status` for scan counters and `flow monitor stop` to return to normal scans. With memory-mapped writes or externally updated files, set `FLOW_NO_MONITOR=1` to force complete reads. See [monitoring](monitor.md) for supported workloads and recovery behavior.

## Compact a local project

Run `flow pack` from the local project. It verifies saved history and creates separate packs for blobs, revisions and operations. Blobs include file contents, snapshot chunks and imported Git metadata. The operation leaves working files, unsaved edits, branch tips, workspace heads and the operation timeline alone. It holds the repository lock and requires free disk space for the new pack alongside the old data. Run it when the project is idle. Use `flow doctor` to check integrity separately.

Large saves write batches of 256 or more distinct candidate blobs directly into packs. Each batch is limited to 16,384 items and 32 MiB of input. Smaller saves and individual files larger than the batch budget use loose objects. New edits can coexist with previous packs. Git imports and recovery create loose objects, so consider running `flow pack` afterwards. No command here prunes unreachable history.

Packs live in `.flow/packs`, `.flow/revisions-packs` and `.flow/operations-packs`. Each immutable pack includes a checksummed index. Small blobs share independently compressed blocks up to 256 KiB. Larger blobs get their own blocks. Flow caps each pack index at 128 MiB. Catalog memory scales with the total number of packed blobs. If the combined index would exceed that limit, manual compaction stops and leaves existing packs in place. The three indexes load independently. Flow verifies all replacement packs before publication and syncs them before removing old copies. An interruption can leave redundant copies or a temporary `.flow/.pack-*` file. Keep the original directory, run `flow doctor` and retry `flow pack` to consolidate published copies. A damaged copy will stop verification. Follow the [recovery guide](recovery.md) if that happens.

**Compatibility** — Flow 0.3 reads 0.2 repositories. Use 0.3 or later for a repository once a pack exists. Portable backups still store individual objects. To get a loose copy, run `flow backup` and `flow recover` into a fresh directory and verify it before switching. Keep a separate backup of your original project.

## Persistence and limitations

The embedded Rust store uses immutable, compressed objects. A BLAKE3 digest of the original bytes identifies each object. A revision contains metadata, parents and a reference to its snapshot. Snapshots are sorted maps of paths, digests and file modes, split into reusable chunks. Reading history can skip the file maps. The service and local store share validation and merge primitives but have different storage formats.

An operation records the previous operation, branch heads, workspaces and the active workspace. Flow syncs newly written data before atomically replacing the current operation pointer. Local saves batch temporary file flushes, then make blob, revision and operation names durable in dependency order. This also works with monitoring off. A failed write may leave unreferenced objects. Backups protect all stored objects, including unreferenced ones. A working-directory replacement is a separate filesystem operation. If a checkout is interrupted, the next local command checks its journal and [finishes recovery](recovery.md#interrupted-checkouts). Never share a writable metadata directory between untrusted projects.

By default on Linux, `save`, `status` and `diff` walk the directory tree and can reuse a tracked file's content ID without opening it. A checksummed index in `.flow/inspect-v1` binds the path and saved content ID to the device, inode, size, mode, and modification and change timestamps. Flow reads new, ambiguous and changed files, including files with timestamps too close to the scan. A missing or damaged index causes a fresh read. Checkout safety checks always read the contents. Avoid concurrent editing during a save. Use a local filesystem that updates change timestamps reliably.

Files may be up to 128 MiB, with an aggregate snapshot metadata limit of 256 MiB. Regular file bytes, owner-executable intent and safe relative symlink targets are versioned. Ownership, other permission bits, hard-link identity, extended attributes, empty directories and special files are outside the model. Read the [measurements](../benchmarks/OFFLINE.md) before moving a large tree.
