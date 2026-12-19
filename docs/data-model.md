# Server history, objects, and recovery

This page describes the shared server. The standalone CLI has its own [local store](local.md#persistence-and-limitations).

A shared Flow repository needs **both PostgreSQL and the object directory**. The database records names, permissions, history, and the hashes of saved files. The files themselves live under `FLOW_DATA`. A workstation's sparse copy contains only selected paths and cannot serve as a repository backup.

## From file bytes to a revision

1. The server hashes the uncompressed bytes with BLAKE3. Files of up to 128 MiB are supported, including empty and binary files. Each repository has a separate object namespace. The on-disk path is `FLOW_DATA/<BLAKE3(repository name)>/<first two digest characters>/<digest>`, using lowercase hex.
2. The storage layer writes a Zstandard stream to a temporary file in the destination directory, syncs its contents, publishes it atomically without replacing any existing object, then syncs the directories. Simultaneous uploads of identical bytes converge on the same file. Reads decompress the object with a size bound and check the original digest.
3. The server records the digest and sizes in `blobs`. Only registered objects in that repository may be attached to a saved revision. An interrupted upload can leave unreferenced bytes on disk. An uncommitted database transaction cannot publish a partial revision.
4. A save records an immutable changeset in `revisions` and moves a workspace head. Each revision carries the authenticated actor, time, message, parent IDs, path patch, and resulting directory root. A merge records a second parent as well. Apply the patch to the **first parent** to reconstruct the result. The initial root is the empty string.

A patch maps relative paths to new file digests. An explicit `null` removes a file. An omitted path remains untouched, including when a caller has never seen that file. Before recording a save, Flow drops redundant entries that repeat existing contents or delete absent files. To replace a directory with a file in one save, the patch must also delete all its files. Conversely, turning a file into a directory requires deleting the old file. Regular files use the bare digest. Executables and safe symlinks use the prefixes `100755:` and `120000:` respectively. A link blob stores the UTF-8 target. The derived `flow_link_roots` table records the nonempty link graph per tree for validation during saves, merges and rebuilds. Ownership and empty directories are omitted.

For example, saving an edit to `src/lib.rs` and deleting `notes.txt` updates two directory nodes, `src` and the root. Unchanged subtrees such as `tests` retain their hashes. The edited file can also share a blob with any other file that has identical bytes.

## Paths and isolation

Flow paths are UTF-8, case-sensitive, and slash-separated. No case folding or Unicode normalization occurs in the server index. Empty components, dot segments, control characters, backslashes, reserved device names, `.git`, and `.flow` are rejected. The limits are 128 components, 255 bytes per component, and 4,096 bytes total. Use a case-sensitive, byte-preserving filesystem for working copies. Two distinct names on the server can alias on case-insensitive or Unicode-normalizing volumes.

The object store never joins an uploaded repository path to its filesystem root. Only hashes become directory and object names. Use a dedicated, private, server-owned data directory with a durable parent on a local filesystem supporting directory sync and atomic no-replace publication. Do not give workers write access to this directory. Local filesystem administrators are trusted. Protect the database and object backups as source code.

## PostgreSQL records

The [history migration](../migrations/0001_flow.sql) defines the authoritative records. The [membership migration](../migrations/0003_member_type.sql) records whether each credential belongs to a person or an agent. Pre-migration scoped credentials retain their agent identity. A human administrator must register a new named account to grant someone approval rights.

| Table | Purpose |
| --- | --- |
| `repositories`, `members` | Default branch, review policy, protected paths, roles, and token hashes scoped to a repository |
| `blobs` | Published object hashes and original and compressed byte counts |
| `revisions` | Immutable patches and ancestry, with a sequence for parent-before-child replay |
| `branches` | Named shared heads |
| `workspaces` | Owner, branch, base revision, current revision, and optional paths. Creating one shares all existing objects. |
| `receipts` | Per-repository and per-actor request keys, fingerprints, and outcomes for safe retries |
| `reviews` | Proposed integration, expected target head, requester, and approval |

The [directory migration](../migrations/0002_storage.sql) defines a rebuildable index, `flow_trees`. Each row represents one directory's immediate children. Its identifier hashes a version prefix and a canonical ordered serialization. A child is either a file digest or another directory hash. The empty tree needs no row.

Sparse reads visit the selected subtrees and their ancestors. An exact file lookup reads the directories on that path in one database round trip. Diffs skip matching hashes and batch reads by directory depth. When checking for conflicts, a diff can be restricted to paths that intersect the incoming changes. The comparison includes both ancestors and descendants to catch file and directory collisions.

For a direct source change whose affected top-level entries have not changed on the destination, the server can graft the already stored subtrees onto the destination in one new root. Changes sharing a top-level entry fall back to the full three-way reconciliation path.

Saves rewrite the maps on changed paths only. Each visited map still costs time and space proportional to its number of immediate children. A single very wide directory costs more to edit than a balanced tree with the same file count. This is a V1 scaling limit worth measuring.

## Backups

Follow [Back up and restore](../README.md#back-up-and-restore) for the Compose commands. The [backup script](../scripts/backup.sh) pairs a PostgreSQL dump with an archive of the object volume. Stop **all writers** during the entire snapshot so the database can only reference objects in the archive. Keep the deployment credentials private and separate. Store the backup outside the repository. Do not use partial snapshots.

Use the [restore script](../scripts/restore.sh) only with a trusted archive, a fresh database, and an empty object directory. Start with the same Flow release and PostgreSQL major version. Isolate the new instance from clients and check the branch head, an older revision, and sample text and binary files against recorded originals. A successful database health check alone says nothing about the stored bytes. Keep the original deployment and backup until verification completes.

## Rebuilding and cleanup

Use the admin rebuild endpoint to recreate derived directory data from changesets. Schedule maintenance, allow for a full history scan, and quiesce writers. The server replays revisions in parent-before-child order under its maintenance lock. A rebuilt root must match the recorded root at every revision. Investigate failures and use a known-good backup for missing or corrupt authoritative data. Rebuilding the index cannot reconstruct lost file bytes.

```sh
# FLOW_TOKEN is the administrative bearer token for the deployment.
curl -fsS -X POST -H "Authorization: Bearer $FLOW_TOKEN" \
  "${FLOW_URL:-http://127.0.0.1:3000}/repos/payments/rebuild"
```

Crash cleanup must run offline. With all servers stopped and a verified backup, quarantine stale `.upload-*` temporary files. Compare each finalized object to the **complete** `blobs` table in the matching repository. Quarantine unmatched objects only after confirming the correct database and volume were paired. Keep every registered object, even if no current branch points to it. Historical revisions, detached workspaces, and uploads awaiting a save may still need it. V1 has no online garbage collector.
