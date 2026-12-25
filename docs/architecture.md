# Flow architecture

## Local mode

The CLI embeds [flow-local](../crates/flow-local/src). It records immutable snapshots and an operation journal in `.flow/`. See [local storage](local.md#persistence-and-limitations), [Git exchange](git.md) and [recovery](recovery.md). Optional Git exchange invokes Git. Normal saves, inspection, merges and backups need no external program.

## Server mode

Flow runs on one server with a private PostgreSQL database and a durable object directory. [Hybrid clients](hybrid.md) save offline and need the network for replication, remote inspection and publication. Direct online clients also require it to save. Server operations never invoke Git, a model or project scripts.

```text
local working files ─ flow-cli ─ flow-client ─┐
HTTP agent (no checkout) ────────────────────┴─ HTTP ─ flow-server
                                                       ├─ flow-core (rules, merges, wire types)
                                                       ├─ SQLx ─ PostgreSQL (state and indexes)
                                                       └─ flow-storage ─ files (compressed bytes)
                                                                       └ PostgreSQL (tree index)
```

## Follow one edit

1. A writer opens a workspace. The server records an owner, branch, revision, and optional paths. If using the CLI, the client materializes the selected files, keeps a manifest in `.flow/`, and excludes its local state from versioning.
2. On a direct server save or hybrid checkpoint, the client hashes local files, uploads new content, and sends path changes. An API agent can do the same with a single path and the base revision. The server checks membership, the expected head, paths, and blob registrations. It records a new revision and moves just this workspace in a single transaction.
3. The writer can inspect the revision before submitting. Submission reconciles the workspace with the current branch, evaluates the resulting patch against repository policy, and either publishes it, records a proposal, or returns an error. The client can sync the combined result into the workspace.
4. Other writers may keep using their previous revisions. Shared history is immutable through Flow's API. A correction is another changeset.

See [concurrency](concurrency.md) for transaction boundaries, [data model](data-model.md) for durability and backups, and [protocol](protocol.md) for requests, response shapes, and recovery.

## Where to work

| Component | Responsibility |
| --- | --- |
| [flow-core](../crates/flow-core/src) | Deterministic path checks, policy checks, text merging and shared DTOs |
| [flow-storage](../crates/flow-storage/src) | Blob integrity, directory maps, sparse queries, indexed diffs |
| [flow-server](../crates/flow-server/src) | HTTP API, roles, transaction handling, graph traversal and publication |
| [flow-client](../crates/flow-client/src) | Blocking Rust library for an authenticated repository, usable independently of the CLI |
| [flow-cli](../crates/flow-cli/src) | Working tree, command handling, local state, human and JSON output |

## Deployment boundary

Use on a trusted private installation. The local Compose example binds HTTP to loopback. Remote use requires a trusted TLS endpoint, authentication, and resource limits. The bootstrap token is a deployment-wide administrator. Provide random, per-repository credentials to other clients. Rotate a member token with the member update endpoint or revoke it. Revocation affects new requests. Stop the service to rotate the bootstrap token or take a consistent offline backup.

Repository members can read all repository data, including historical revisions, uploaded objects by ID, and other workspaces. Sparse views narrow the requested files. They provide no confidentiality boundary. Blocked paths protect integration into branches. Writers may still upload bytes or save private work on those paths. Treat every saved secret as exposed to repository members. Removing a file from a later revision leaves it in history.

## Deployment limits

Working trees preserve file bytes, paths, executable bits and safe relative symlinks. They omit server history and empty directories. Use the [recovery procedure](../README.md#back-up-and-restore) to protect both stores. Keep the old system authoritative during a trial. Test a separate restoration and compare contents before depending on a deployment.

The HTTP service buffers individual objects and JSON requests, up to 128 MiB per request. Size concurrency limits for the largest files you expect. Very wide directories, deep merge graphs, full worktree scans, and many small file transfers are distinct bottlenecks. Hybrid and connected local checkouts overlap up to eight requests for files of at most 512 KiB, then move larger files one at a time. They fall back to single requests with short retries when the server returns 429 or a 5xx status. Each overlapping request uses its own connection, so allow for eight open files per client that is opening or sending a checkout. Direct server checkouts still transfer files sequentially. There is no distributed failover or untrusted multi-tenant hardening in this release.
