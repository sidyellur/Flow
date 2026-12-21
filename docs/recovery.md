# Local history, backup, and recovery

These commands apply to a **local** Flow repository. They run offline. A checkout backed by a shared Flow server needs a [database and object store backup](data-model.md#backups) on the server.

**A backup includes saved history only.** Preserve unsaved edits, ignored files, and any local recovery folders separately before attempting repairs. Keep the original directory intact. Use backups from a trusted source and keep copies on separate storage. The archive contains historical file contents, including files subsequently deleted. It is checksummed and unencrypted.

## Interrupted checkouts

Since 0.4.1 Flow journals changes to an existing local workspace during switch, start, sync, merge, undo and restore. If a command fails partway, Flow attempts to roll back before releasing the checkout lock. If the process is interrupted, run `flow status` from the project root before making new edits. Flow keeps a published operation or completed restore. Otherwise it restores the previous working files. You can retry recovery after another interruption.

If recovery finds a conflicting local edit or an unsafe path, preserve a copy of the checkout including `.flow/checkout-v1`. Move the conflicting files outside the checkout, fix any permissions and retry `flow status`. Compare your files before reapplying edits. Keep original backups. This mechanism covers process interruption and ordinary installation failures. Sudden power loss or disk damage can still require a backup.

The journal applies to new operations. Earlier versions and direct server checkouts can leave `.flow/recovery-*` folders without enough information to resolve the interruption automatically. Keep those folders and compare them with a clean copy. Flow only removes its own recognized temporary files under the checkout lock.

## Make and test a backup

From a local repository, select an existing private directory **outside** any Flow or Git checkout. Both backup and recovery check for enclosing `.flow` and `.git` entries to help keep archives and saved history out of other projects. The example creates fresh paths on the same machine for a test restoration.

```sh
safe="$(mktemp -d)"
flow doctor
flow backup "$safe/project.flowbackup"
flow recover "$safe/project.flowbackup" "$safe/restored"
(
  cd "$safe/restored" || exit 1
  flow doctor
  flow status
  flow history
  flow workspaces
)
```

Recovery checks the expanded size of the active working tree before creating the destination. It counts every copy of a shared blob. The default limit is 1 GiB. For a larger trusted tree, set `FLOW_RECOVER_MAX_BYTES` to a byte count, for example `FLOW_RECOVER_MAX_BYTES=4294967296 flow recover "$safe/project.flowbackup" "$safe/restored"`. On Unix, including Linux and macOS, Flow also checks available file blocks and stops if it cannot determine free space. Leave extra space for directories, metadata and temporary storage. The check does not reserve space.

Compare the two doctor reports. Inspect representative historical files with `flow show REV PATH` and confirm the expected branch and workspace heads before using the restored copy. Copy the verified archive to a separate device or a backup service you trust.

Backups never replace an existing file. Recovery requires a **new directory name**, even if an existing directory is empty. Both commands require a writable parent directory. Recovery also works from outside a repository when the original `.flow/HEAD` is corrupt or the entire project has been lost. On failure keep the original and the archive, and retry with a new destination after correcting the error.

## Packed and loose repositories

The same backup command handles packed, loose and mixed storage. Flow checks each physical copy, including overlapping packs left by an interrupted cleanup. A backup contains each distinct object once, with the same IDs as the original. Recovery writes individual objects, so plan enough space for the expanded copy. Run `flow pack` on a verified recovery to compact it again. Backups remain compatible with Flow 0.2, which needs a fresh, loose copy to access the contents of a packed project.

## Understand and recover workspace changes

`flow history` follows revision ancestry. The **operation timeline** follows repository actions, including moves of workspace and branch heads. Run `flow timeline --limit 20` to see recent actions, newest first. For automation, `flow timeline --json` includes each operation ID, its previous ID, a Unix timestamp in seconds, a message, and the list of removed workspaces.

If you removed a workspace named `experiment`, recover its most recent saved state by name.

```sh
flow timeline
flow workspace recover experiment
flow workspaces
flow switch experiment
```

Recovery reintroduces the name and saved revision as a new operation. Existing names are protected. Switching remains a separate action so recovering the pointer leaves your current files alone. Check `flow status` and save any local edits before switching.

## Optional automatic snapshots

Set `FLOW_BACKUP_DIR` to an existing, absolute, private directory outside your checkouts. Use a dedicated directory per project.

```sh
export FLOW_BACKUP_DIR="$(mktemp -d)"
# Edit and test the project first.
flow save "Keep the verified change"
ls "$FLOW_BACKUP_DIR"
unset FLOW_BACKUP_DIR
```

When enabled, initialization, Git import and local operations that change the operation head request a snapshot named `<operation-id>.flowbackup`. Read-only commands such as `status` and `doctor` leave the directory untouched. Check for warnings after each change. A successful save still succeeds if the backup fails. In JSON mode, a `backup_warning` on standard error reports the problem. Check the new local revision and take a manual backup to a fresh path.

Monitor free space and arrange your own retention. Every archive contains a complete copy of the object store. Creating one after each change adds time and disk usage proportional to repository history. Import snapshots preserve the Git branches and commit metadata imported into Flow. Maintain your original Git backup for tags and other data outside the scope of import.

## What the checks cover

- `doctor` takes the local repository lock and checks the store, including older operations, all revision parents, branch and workspace pointers, file content, symlinks, and preserved Git commit metadata. It also reads objects no longer referenced by the current state. Decompression and hash checks run against each object's content ID. A missing or corrupt object stops the check with an error. After any pending checkout recovery, the integrity check leaves working files alone.
- `backup` checks the source under that same lock, writes a temporary archive, flushes it, checks the whole-file digest, then publishes without replacing another file. The archive omits transient files, locks, and mutable checkout state.
- `recover` verifies the checksum and format before interpreting records. It extracts only hexadecimal object IDs into a temporary store, verifies that store with the same checks as `doctor`, then claims the fresh destination and materializes the active saved tree. The other workspaces remain available by name.
- Integrity checks detect accidental damage. They cannot authenticate the author of a backup, identify a rollback to a valid older head, prove the presence of unsaved edits, or repair lost file contents. Keep multiple independent snapshots.

### Archive format

The version marker is `FLOWBK01`, followed by the 64-byte hexadecimal operation head. Three sections follow in order, containing operations, revisions, and blobs. Each begins with an unsigned 64-bit count. Each record stores a 64-byte lowercase hexadecimal ID, an unsigned 64-bit compressed length, and that many bytes of the stored Zstandard object. All integers are little-endian. A 32-byte BLAKE3 digest covers every preceding byte. Save the matching Flow release alongside long-term archives.
