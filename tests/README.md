# Acceptance tests

For offline checks build the CLI with `cargo build --locked --bin flow` and run `python3 -m unittest discover -s tests -p test_offline.py -v`. Repeat with `test_bridge.py`, `test_incremental.py`, `test_pack.py`, `test_recovery.py` and `test_faults.py` for Git exchange, Linux file-read tracing, compaction, archive verification and failure injection. The complete suite below also covers the connected local workflow using a disposable server. Use Git 2.47+ for the full exchange tests.

Run `python3 tests/test_filesystem.py -v` for checkout creation and case-sensitive filenames. Set `FLOW_CASE_SENSITIVE_DIR` and `FLOW_CASE_INSENSITIVE_DIR` to writable directories on the respective volumes for full coverage. The suite checks each override and fails on a mismatched volume. With no overrides, only tests compatible with the system temporary directory run.

For the Linux watcher tests use `python3 -m unittest discover -s tests -p 'test_monitor*.py' -v`. They need Linux inotify, local Unix sockets and process file descriptors for the fault tests. They create disposable checkouts, run private workers and exercise interruption, malformed replies, event loss, aliasing and full-read fallback.

The Python 3.9+ suite drives the real CLI and HTTP service with the standard library. It creates repositories with randomly generated names and test memberships. Use a **disposable** PostgreSQL database, object directory, and administrator token. The suite leaves the repositories intact for inspection.

From the repository root, build both binaries. Set `DATABASE_URL` to an empty test database and run the full suite.

```sh
cargo build --workspace --locked
export FLOW_SERVER=target/debug/flow-server
export FLOW_BIN=target/debug/flow
export FLOW_DATA="$(mktemp -d)"
export FLOW_TOKEN="$(python3 -c 'import secrets; print(secrets.token_hex(24))')"
python3 -m unittest discover -s tests -v
```

With `FLOW_SERVER` set, the suite starts a server on an ephemeral loopback port and stops it on exit. The restart test abruptly kills that child during a partial request, then checks the previous state, historical content, and idempotency after restart. Keep the same database and object directory together across restarts.

For an existing **test** deployment, unset `FLOW_SERVER` and set `FLOW_URL`, `FLOW_TOKEN`, and `FLOW_BIN`. The restart check is skipped in this mode. With either setup the suite covers sparse CLI edits, local recovery, concurrent saves and integrations, idempotency, conflicts, repository boundaries, review and path policy, and index rebuilding. It exercises correctness on small workloads. Use the separate benchmarks for performance comparisons.

`test_cross_mode.py` runs the same merge scenarios through a local project and a server checkout and requires matching decisions, conflict reports and resulting files.

## Repository round trip

The full suite also runs the hybrid tests. Run one suite at a time with `python3 -m unittest discover -s tests -p test_hybrid.py -v` and the same disposable server settings.

| Suite | Coverage |
| --- | --- |
| `test_mode_parity.py` | Cross-mode merge decisions, resulting bytes and conflicts, including criss-cross histories |
| `test_server_modes.py` | Raw mode tags, symlink validation across merges and rebuilds, file versus directory conflicts |
| `test_hybrid.py` | Checkpoint provenance, retry, takeover, sparse recovery, multiple owners, rejected writes, and overlapping, deferred and failed file transfers |
| `test_coordination.py` | Delegation, expiry, ownership, races, activity bounds and overlap semantics |
| `test_replication.py` | Worker startup, stop and restart, revoked credentials, optional announcements and foreground saves during a blocked request |

For larger multi-user workloads, see [hybrid benchmarks](../benchmarks/HYBRID.md).

To check the repository itself, set `FLOW_URL` and `FLOW_TOKEN` to an isolated local test deployment. Run `python3 tests/source_roundtrip.py` from this Git checkout with Git, tar, and a built CLI available. This copies all committed files at HEAD into a **new** repository on the configured Flow server and compares every path and byte after reopening. It leaves that test repository on the server. No Git history, permissions, or uncommitted files are imported.
