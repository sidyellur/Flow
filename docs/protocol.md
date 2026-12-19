# Flow HTTP API

An agent can read a pinned file, propose changes, and check the result without a working directory. The server defaults to `http://127.0.0.1:3000`. Use a TLS reverse proxy for other hosts. Bearer tokens travel in the clear over plain HTTP. Never send them in the URL.

## Try a complete submission

On a disposable deployment, set `FLOW_TOKEN` to the server's bootstrap token and optionally set `FLOW_URL`. From the source directory run the [Python example](../examples/agent.py) with Python 3.10+.

```sh
python3 examples/agent.py
```

It creates a demo repository and a writer account, switches to that account, saves one file, submits to `main`, replays the submission, then checks the candidate's file bytes. Both calls must return the same outcome. To write a new file in **an existing test repository**, use a writer token for that repository and pass its name as an argument. Both modes leave the submitted history and workspace in place.

## Conventions

- Use `Authorization: Bearer <token>` except for `GET /health`. Send JSON with `Content-Type: application/json`. Use `application/octet-stream` for binary uploads. The body limit is 128 MiB. JSON request objects reject unknown fields.
- Names of repositories, members, branches, and workspaces use 1–64 ASCII letters, digits, dots, underscores, or hyphens. Start with a letter, digit, or underscore. Repository names are single identifiers.
- Revision IDs are opaque UUID strings. Supply a revision ID wherever the tables use `rev`. Resolve a moving branch once through `GET /branches` and pin subsequent reads to its `head`.
- Use relative UTF-8 paths with `/` separators. Percent-encode path components and query values when building URLs. Each path permits at most 128 components, 255 bytes per component, 4,096 bytes total. No empty segments, dot segments, backslashes, control characters, trailing spaces or dots, Windows device names, or reserved characters `: " < > | ? *`. The names `.flow` and `.git` are reserved at every level regardless of ASCII case.
- A tree maps paths to BLAKE3 hashes of uncompressed file content. Regular files use the plain hash, executables use `100755:HASH`, and links use `120000:HASH` for a validated relative target. Download blobs by bare hash. A patch maps changed paths to replacement entries or `null` to delete a file. Omitting a path leaves it unchanged. A zero-byte file has a real hash.
- A path filter matches the exact path or its descendants. For example, `src` matches `src/lib.rs` and excludes `src2/lib.rs`. Sparse paths limit work in a workspace. Read access is repository-wide.
- See [the wire types](../crates/flow-core/src/protocol.rs) for exact field types. In the tables below, braces list object fields, brackets denote arrays, and `?` marks optional fields.

See [agent delegation and activity](coordination.md) for owner-scoped, expiring credentials, heartbeat payloads and overlap hints. [Hybrid checkpoints](hybrid.md) use the existing changeset endpoint with optional `checkpoint` metadata containing `local_id` (64 lowercase hex digits) and `task`. The local ID is client-supplied. Server revision IDs remain authoritative.

## Access

The server's `FLOW_TOKEN` authenticates the global human administrator `admin`. Use it to bootstrap the repository and issue a **distinct** high-entropy token per person or agent. Member tokens scope requests to one repository. Use 16–512 printable non-space ASCII characters. The server stores a digest of each member token.

Set `actor_type` to `human` for a person. It defaults to `agent` on creation. Only people can receive the `admin` role. Agents can be readers or writers. This distinction is enforced on credentials. Keep all human credentials away from automation. Flow cannot tell who is physically using a token, and a human administrator can approve their own submission.

| Role | Authority |
| --- | --- |
| `reader` | Read repository content, history, workspaces, and policy. |
| `writer` | Reader access plus creating workspaces, uploading blobs, saving, and submitting. Writers can only mutate their own workspaces. |
| `admin` | Also create branches, manage members and policy, approve submissions, manage other workspaces, and rebuild indexes. |

## Endpoints

`GET /health` returns `{"status":"ok"}` after a database probe. `POST /repos` with `{"name":"payments"}` creates an empty initial revision and returns the branch object `{name, head}` for `main`. Repository creation requires the bootstrap token.

All routes below have the prefix **`/repos/{repo}`**.

### Revisions and content

| Method and route | Request | Response |
| --- | --- | --- |
| `GET /branches` | | `[{name, head}]` |
| `POST /branches` (admin only) | `{name, at}` | `{name, head}` |
| `POST /blobs` | Raw file bytes | `{hash}` |
| `GET /blobs/{hash}` | | Raw file bytes |
| `GET /files/{path}?at=rev` | | Raw file bytes |
| `GET /tree?at=rev` | Optional `path` query filter | Tree |
| `GET /diff?from=rev&to=rev` | | Patch taking `from` to `to` |
| `GET /merge-base?from=rev&to=rev` | | `{id}` for a common ancestor |
| `GET /history?at=rev` | Optional `limit` (1–10,000, default 100) and exact file `path` | Array of commits, newest first, including both sides of merges |
| `GET /changesets/{id}` | | `{commit, changes, checkpoint?}` with a patch relative to the first parent |

A commit contains `id`, ordered `parents`, `author`, `author_type`, `message`, and `timestamp`. A merge preserves both parent IDs. Uploads alone create no revision.

### Workspaces and integration

A workspace contains `name`, `owner`, `branch`, `base`, `head`, and `paths`. When creating one, omit `at` to start from the branch head. Omit `paths` or provide `[]` for the full tree.

| Method and route | Request | Response |
| --- | --- | --- |
| `GET /workspaces` | | Array of workspaces |
| `POST /workspaces` | `{name, branch, at?, paths?}` | New workspace |
| `GET /workspaces/{name}` | Optional `?write=true` checks write authority | Workspace, plus `writable: true` when verified |
| `DELETE /workspaces/{name}?head=rev` | Expected head in query | Removed workspace |
| `POST /workspaces/{name}/sync` | `{expected_head, at, key}` | Workspace after incorporating revision `at` |
| `POST /changesets` | `{workspace, expected_head, message, changes, key, checkpoint?}` | `{id}` of saved revision |
| `POST /submissions` | `{workspace, expected_head, target, key, expected_target?}` | Outcome |
| `GET /reviews` | | Open requests, newest first. Each contains `candidate`, `target`, `expected`, `requester`, and `stale`. |
| `POST /approvals` | `{candidate}` | Outcome |

Save changes with a nonempty patch in `changes` and a message up to 16 KiB. Upload referenced blobs to the same repository first. The server advances the workspace head without moving the target branch. Use the returned ID as `expected_head` for submission. Set `target` to the destination branch name and optionally set `expected_target` to a specific destination revision. Sync integrates into the workspace only. Submit integrates into the branch and leaves the workspace intact.

An outcome contains `status`, `head`, and `candidate`. For `integrated`, the candidate is the integrated revision. For `pending_review`, the branch stays at `head`. To review pending changes, call `GET /reviews` or run `flow reviews`. Each request pins its target branch to the revision in `expected`. Compare `expected` and `candidate` through the diff endpoint before approving the exact candidate ID as an administrator.

If `stale` is true, the target moved. Ask the requester to submit the saved work with a fresh retry key. A false value is a point-in-time check. The server checks the current target and policy again at approval.

### Administration

| Method and route | Request | Response |
| --- | --- | --- |
| `GET /policy` | | `{review, blocked_paths}` |
| `PUT /policy` | `{review, blocked_paths}` | Updated policy |
| `POST /members` | `{name, role, token, actor_type?}` | `{id}` containing the member name |
| `PUT /members/{name}` | `{name, role, token}` with matching name | Member ID after token or role change. The original actor type is permanent. |
| `DELETE /members/{name}` | | Revoked member ID |
| `POST /rebuild` | | `{id}` of main head |

`review` is a boolean. `blocked_paths` is an array of path prefixes that prevent integration, including changes that remove matching files. These checks are server-side rules. The server never executes project scripts. Revocation invalidates the token and reserves the member name. Use the update operation to rotate an existing member's token.

## Retries and conflicts

For saves, syncs, and submissions, generate a fresh `key` string per logical operation (up to 128 bytes). Persist the request before sending. If the response is lost, replay **the same body and key** as the same actor. A stored result describes the original operation. Fetch the live branch or workspace to see subsequent updates. Reusing a key for a different operation is an error. Use bounded backoff on a `retryable` error.

Flow errors have `code`, `message`, `retryable`, and `conflicts`. A conflict entry contains `path`, `kind`, and the blob hashes `base`, `ours`, and `theirs`. A missing file is represented by `null`. During submission, ours is the workspace and theirs is the destination.

| Condition | Client action |
| --- | --- |
| `unauthorized` or `forbidden` | Check the token, scope, and workspace owner. |
| `invalid_request` or `not_found` | Inspect the message, parameters, and pinned revision. |
| `key_reused` | Find the original request before deciding whether the new operation requires a new key. |
| `stale_head` | Read current heads and reconcile changes before making a new request. |
| `busy` | Retry the unchanged request with backoff. |
| `ambiguous_base` | The merge-base query found several maximal common ancestors. Identical trees can still sync or submit. For differing trees, reapply the intended edits in a fresh workspace at the target. |
| `validation_failed` | Inspect the policy and correct the candidate. |
| `conflict` | Examine the conflicting versions and resolve them explicitly. |

Automatic merging handles identical results, one-sided changes, and compatible line edits. Conflicting text edits return `overlap`. Concurrent creation and edit/delete conflicts return `add_add` and `delete_edit`. A path used as both file and directory yields `file_directory`. Divergent edits of non-UTF-8 or NUL-containing files return `binary`. Text beyond 256 KiB or 4,096 lines per side can return `too_large`.

For manual resolution, preserve the original workspace. Create another workspace pinned to the current target, reapply all intended changes including the resolved files, save, and submit with `expected_target` set to the pinned revision. If the branch changes again, review the new diff before retrying. Never replace the destination with a stale working tree.
