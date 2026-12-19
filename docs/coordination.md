# Coordinating people and agents

Give each agent its own repository credential and workspace. A person can run many agents, and multiple people can do this in the same repository. To see who is currently working on a file, opt in to activity announcements. An overlap is an early warning. It never reserves a file or blocks a save, sync, review or submission.

## Onboard a team

1. Use the server's bootstrap administrator to [create the shared repository](protocol.md#endpoints) with `POST /repos`. Keep the bootstrap token with the operator.
2. A human administrator registers each teammate through `POST /repos/payments/members` with a unique `name`, a fresh random `token`, an explicit `actor_type` of `human`, and a `role`. Choose `writer` for contributors. Give `admin` only to people trusted to manage access, policy and approvals.
3. Deliver each credential privately. Each person sets their own `FLOW_TOKEN` and delegates separate credentials to their agents. Use unique agent and workspace names across the repository.
4. If submissions need review, set `review` to true with [the policy API](protocol.md#administration), preserving any blocked paths. Currently **any human administrator can approve**, including the author of a submission or the owner of the submitting agent. Flow verifies that approval is by an administrator and checks the pinned candidate and target. Teams that require independent review must arrange that separately.

## Give one agent access

Start with a [human member credential](protocol.md#access) in `FLOW_TOKEN` and a trusted deployment in `FLOW_URL`. Use HTTPS off localhost. For example, a writer on the `payments` repository can register an agent to work on refunds.

```sh
export FLOW_AGENT_TOKEN="$(openssl rand -hex 32)"
flow agents --repo payments add alice-refunds --role writer --ttl 3600
flow agents --repo payments
```

The example grants one hour of access. Omit `--ttl` for 24 hours. Allowed lifetimes are 1–2,592,000 seconds (30 days). The server enforces the deadline on authentication and lists it as Unix seconds. Activity announcements do not extend credentials.

Install the value of `FLOW_AGENT_TOKEN` as the agent's **own** `FLOW_TOKEN` through your secret manager, then run `unset FLOW_AGENT_TOKEN` in the human shell. Keep the owner's credential out of the agent environment. Use a distinct random secret for each agent. Flow stores a digest and never includes the token in the agent list.

In the agent environment, open a separate hybrid checkout.

```sh
flow open payments refunds --hybrid --workspace refunds-01 --task "Check duplicate refunds"
cd refunds
flow activity
```

For a one-time announcement, use automatic paths or identify a file and optional lines. A new announcement replaces the entire previous one in this workspace. Automatic selection is capped at 128 paths and 8 KiB of path text, so use explicit paths when a particular file matters.

```sh
flow activity --announce
flow activity --path src/refund.rs --lines 5-10
flow activity --clear
```

For ongoing announcements from a hybrid checkout use `flow replicate start --activity`. This also enables background replication. Replication without `--activity` leaves announcements off. A running publisher can send another announcement after a manual clear.

From the human shell you can inspect the team and withdraw the agent's access.

```sh
flow --json activity --repo payments
flow agents --repo payments revoke alice-refunds
```

## Who can do what

- A human reader can delegate read access. A human writer or administrator can delegate read or write access. An agent cannot delegate, administer the repository or approve submissions.
- The server binds the agent to the authenticated person. It checks the owner's current role at authentication on each request. A downgrade to reader caps all delegated agents at read access. Revoking a person also invalidates all their delegated credentials. Restoring the person leaves those agent tokens invalid.
- The owner or a human administrator can revoke one agent. Its name, workspace and history stay associated with the same identity. Only an administrator can rotate an existing credential via the [member API](protocol.md#administration). Rotation preserves the actor type and owner. Rotating a delegated agent issues a fresh 24-hour lifetime. Expired credentials remain inactive until rotated.
- Existing agents and service accounts created directly through `POST /members` have a null owner and no automatic credential deadline. Administrators manage those accounts separately. Use `POST /agents` for delegation.
- Every repository reader can see agent names, owners, effective roles and active status, as well as live task descriptions and paths. Keep secrets out of task text. A hybrid checkpoint also records the task in durable revision metadata, even when live announcements are off. Only the authenticated writer who owns the workspace can publish or clear its activity. This applies even to administrators and to the human who delegated the agent.

## How overlap hints work

Flow compares distinct active workspaces on the same branch in the same repository. A path matches itself or an ancestor at a slash boundary. For example, `src` matches `src/lib.rs` and excludes `src2/lib.rs`.

For the same path on the same workspace base revision, both senders may specify one-based inclusive line numbers **in that base revision**. Ranges 5–10 and 10–12 overlap. Ranges 5–10 and 11–12 are disjoint. If the bases differ or either range is absent, Flow warns on the whole path. Omit lines if you cannot map local edits back to the base.

Each response is a snapshot. Offline edits, concurrent requests, expired announcements and unreported paths can all leave the list incomplete. A clash can still occur at integration time. Each entry includes at most 16 hints and 8 KiB of path text in its hints. Check `truncated` before relying on the summary.

## HTTP API

Use the [normal bearer authentication and name rules](protocol.md#conventions). Prefix these routes with `/repos/{repo}`. The [wire types](../crates/flow-core/src/coordination.rs) define the JSON fields.

| Route | Request | Response |
| --- | --- | --- |
| `POST /agents` | `{name, role, token, ttl_seconds?}` | `{name, role, owner, active, expires_at}` |
| `GET /agents` | | All agents, including revoked names |
| `DELETE /agents/{name}` | | `{id}` with the agent name |
| `POST /activity` | One heartbeat, as below | Current activity and overlap hints for the workspace |
| `GET /activity` | | Live activities and hints ordered by workspace |
| `DELETE /activity/{workspace}` | | `{id}` with the workspace name. Safe to repeat while the workspace exists |

```json
{
  "workspace": "refunds-01",
  "task": "Check duplicate refunds",
  "paths": [
    {"path": "src/refund.rs", "lines": [5, 10]},
    {"path": "tests/refund.rs"}
  ],
  "ttl_seconds": 30
}
```

Supply a nonempty, single-line task of at most 256 UTF-8 bytes and up to 128 distinct paths totaling at most 8 KiB inside the workspace's sparse scope. An empty array is valid. The server derives the actor, human owner, branch, base and current server head. The sender describes its intended work. The server does not inspect unsaved files.

The independent activity lifetime defaults to 30 seconds and can be 1–300 seconds. Refresh before expiry while the task is active. The server reports `expires_at` in Unix seconds rounded up. Expired records disappear from queries and no longer generate hints. PostgreSQL retains at most one row per workspace until replacement, clearing or workspace deletion. Expiration is a visibility limit, so do not rely on it to erase sensitive data.
