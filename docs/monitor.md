# Watch a local checkout on Linux

When you repeatedly edit a few files in a large working copy, an optional local worker can tell Flow which paths need inspection. It uses Linux inotify. Each checkout has its own worker. It runs offline, requires no server or credentials and starts only when requested.

## Try it

Run these commands inside an existing local Flow checkout.

```sh
flow monitor start
flow monitor status
# Edit a file with your usual editor.
flow status
flow diff
flow save "Describe the change"
flow monitor status --json
flow monitor stop
```

Start once per checkout. Startup registers the tree and inspects pre-existing edits, so budget time for that initial scan. Starting again returns the active worker's status. You can save immediately after an edit. Running `status` or `diff` beforehand is optional. Stop the worker before moving a checkout or updating the CLI. Start again after a restart or recovery. Saving, inspecting, restoring and backing up still work with monitoring off.

The JSON for `start`, `status` and `stop` includes the following fields.

| Field | Meaning |
| --- | --- |
| `running` and `pid` | Whether a worker responded, and its process ID when running |
| `ready` | A baseline is available. The next command still checks the checkout and current operation. |
| `fast_scans` | Completed inspections or saves that used the worker's candidate paths |
| `full_scans` | Completed scans that traversed the checkout and reported the result back to the worker |

Counters last for the worker's lifetime. Failed commands, a missing reply, a bypass and a change set too large to acknowledge may leave them unchanged. A missing worker does not restart itself.

## When to use a full read

**Use a local disk and ordinary file writes.** Linux inotify can miss writes through shared memory mappings, changes from remote clients, changes to mounts and writes made outside the local filesystem's notification mechanism. In particular, an application can change an already dirty mapped page without updating file timestamps. The worker and the ordinary timestamp index can both miss that edit.

After the writer finishes, use `flow status --verify`, `flow diff --verify` or `flow save --verify "message"` for an individual command. A verified save reads all contents, including files without events, even if you also edited other files. For an entire session with these workloads, stop monitoring and run Flow with `FLOW_NO_MONITOR` set. This bypasses **both** the worker and metadata hints for local `status`, `diff` and `save`, forcing content reads. The same setting works for a one-off check while monitoring is active.

```sh
export FLOW_NO_MONITOR=1
flow status
flow diff
flow save "Save after external updates"
unset FLOW_NO_MONITOR
```

Restart the worker after a change in mounts or a period of external filesystem updates. Use one writer per checkout, and avoid editing files while a save or checkout is running. A save is an atomic publication of recorded history. It cannot freeze other programs' writes to the working directory.

## How Flow decides what to read

- The worker registers directories and regular files, including inode watches for hard links. It skips the root `.flow` directory and Git metadata. Ignored paths may still consume watches. The worker holds path names in memory. It never supplies saved file bytes or edits project files.
- For each query, the worker writes a private marker on the same event queue and processes earlier events. The CLI checks the checkout identity and the current operation ID under the ordinary repository lock. It reads candidate files from disk and keeps previous unsaved changes visible across repeated inspections.
- Each query consumes the previous baseline. Only a matching acknowledgement can install a new one. A save acknowledges after the new operation is published. Edits arriving during the command are carried into the next query.
- Missing or delayed replies, invalid responses, lost watches, overflowing event queues, directory changes, ignore rule changes, workspace switches and interrupted saves can trigger a complete tree walk. A tracked symlink, changed hard link, active restore, more than 128 candidate paths or over 32 MiB of changed data in a save can also trigger the regular scanner. An ordinary walk can still reuse the checksummed stat index. Checkout safety checks always read file contents.
- The worker uses a private Unix socket in `.flow/monitor-v1` and checks the peer's user ID. The socket and the in-memory state are excluded from history and backups. Flow needs Linux with inotify, Unix sockets and `/proc/self/fd` available. Watch limits are shared across a user's checkouts. If registration fails, keep using the regular scanner or stop workers on inactive projects. Flow does not change system limits.

See the [benchmarks](../benchmarks/MONITOR.md) for the cost of startup, ordinary saves, and comparison with Git's built-in filesystem monitor. See [local projects](local.md) for backup, storage and workspace behavior.
