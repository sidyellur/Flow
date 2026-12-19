# Flow

**Version control for humans and concurrent agents.** Flow is a self-hosted, online-first version control system written in Rust. A developer can save a revision without moving a shared branch. An agent can read and update a few files through HTTP without copying the rest of the repository.

```text
                 ┌── workspace A ── save ── submit ──┐
main @ r1 ──────┤                                   ├── main @ r3
                 └── workspace B ── save ── submit ──┘
```

A workspace points to an immutable revision. On submission, Flow checks the proposed result against the current target, merges compatible changes, enforces repository policy, and advances the branch atomically. If there is a conflict, both saved versions remain available. All of this runs without an AI model.

**V1 is experimental.** Try a disposable project first. Keep your current version history and independent backups until you have tested recovery and your workload. Flow uses its own protocol. It cannot open a Git repository in place or exchange commits with a Git remote.

[Quickstart](#quickstart) · [Commands](#everyday-commands) · [HTTP API](docs/protocol.md) · [Git comparison](benchmarks/RESULTS.md) · [Recovery](#back-up-and-restore)

## Quickstart

Use a Linux host with Docker Compose v2, BuildKit, stable Rust (1.96+ with Cargo and a C compiler), and OpenSSL. Start in the directory containing this README. The server image and local CLI are separate builds. Compose stores PostgreSQL metadata and immutable file objects in two persistent named volumes. It publishes only the HTTP port, on loopback.

```sh
# Once per deployment. Creates a private .env with fresh random credentials.
sh scripts/setup.sh
export FLOW_TOKEN="$(sed -n 's/^FLOW_TOKEN=//p' .env)"
export FLOW_URL=http://127.0.0.1:3000
docker compose up --build -d --wait

# Use the local CLI without replacing any existing "flow" program.
cargo build --locked --release --bin flow
export PATH="$PWD/target/release:$PATH"
flow --help
```

Use an empty directory **outside** the checkout for your first project. `flow save` records changes on the server under your workspace. `flow submit` proposes the saved revision for integration into `main`.

```sh
cd "$(mktemp -d)"
flow init payments
cd payments
flow start "Fix duplicate refunds"
printf 'Check the transaction ID before retrying.\n' > refunds.txt
flow status
flow diff
flow save "Document the retry rule"
flow submit

# Inspect the shared result through a new workspace.
cd ..
flow open payments observer
cat observer/refunds.txt
```

Return to the directory containing this README to manage the deployment. For subsequent sessions, repeat the `FLOW_TOKEN`, `FLOW_URL`, and `PATH` exports from the checkout. To install the CLI for your user, run `cargo install --locked --path crates/flow-cli` and check that Cargo's binary directory is on your path. If the port is occupied, set `FLOW_PORT` before starting Compose and use the corresponding address for `FLOW_URL`.

Run `docker compose stop` to pause the deployment and `docker compose up -d --wait` to resume. Retain the same .env file and project name. Removing the volumes destroys repository data.

## Everyday commands

| Command | Effect |
| --- | --- |
| `flow init REPO [DIR]` | Create a repository and open a workspace in a new or empty directory. |
| `flow open REPO [DIR]` | Open an existing project as a writer or administrator. Add `--branch NAME` or repeat `--sparse PATH` for selected files or directories. |
| `flow start "Task description"` | Start a new workspace at the latest target after integration, or continue from your saved work while integration is pending. Use `--branch main` for the latest main. |
| `flow status` | Inspect edits and compare workspace and target state. |
| `flow save "Message"` | Save changes to tracked files, deletions, and new unignored files as an immutable server revision. |
| `flow submit` | Integrate into the target branch or return a conflict, policy failure, or review request. Run `flow sync` to bring other integrated edits into your workspace. |

**Check your files before saving.** Keep credentials outside the workspace. V1 tracks file bytes and paths, up to 128 MiB per file. It does not preserve executable bits, symlinks, ownership, or empty directories. Use a case-sensitive filesystem. See the [storage model and path rules](docs/data-model.md).

### Keep generated files out of history

In a full checkout, save a `.flowignore` in the workspace root alongside your source. Each rule names one literal repository-relative file or directory. Trailing slashes are optional. Blank lines and lines beginning with `#` are ignored. Globs and negations are unsupported.

```text
# Rust and JavaScript build products
target/
node_modules/
scratch/debug.log
```

Flow also skips new `.env`, `.env.*` (except `.env.example`), and `.git` paths. Rules only exclude **new** files. Tracked files remain tracked even after you add a rule. Explicit `restore` and `undo` operations can bring back historical files that match today's rules. Check `flow status` before saving.

### Inspection, branches, and recovery

- `flow diff`, `flow history --path refunds.txt`, `flow show REV`, and `flow show REV refunds.txt` inspect current edits, saved history, change details, or exact historical bytes.
- `flow workspaces`, `flow workspace create NAME`, `flow switch NAME`, and `flow workspace remove NAME` manage isolated work. Keep each checkout under the control of a single writer.
- `flow branch NAME` creates a branch at the current saved revision. `flow merge NAME` brings a branch into your workspace. Use `flow submit` to publish.
- On a conflict, inspect `flow conflicts`. Read a saved side with `flow conflicts --path refunds.txt --side theirs` and redirect it outside the workspace. The other sides are `ours` and `base`. Start a fresh workspace with `flow start "Resolve refunds" --branch main`, reapply the desired edits, inspect the diff, save, and submit. The original workspace still holds your changes.
- If policy requires review, an administrator can run `flow reviews`, inspect the proposed revision, and run `flow approve CANDIDATE`. Submit a stale candidate again against current state using a fresh `flow submit --key NEW_UNIQUE_KEY`.
- `flow restore REV` loads an old revision into clean working files. Check the diff before saving. `flow undo` creates a compensating save for the current head relative to its first parent. Inspect the result before submitting it to the shared branch.
- If a checkout is interrupted, preserve the working directory including `.flow/` and inspect any `.flow/recovery-*` entries. Reopen a clean workspace elsewhere and compare your files before replacing anything.

## Agents and permissions

Use `flow status --json` for automation or operate directly through the [HTTP API](docs/protocol.md). The [Python example](examples/agent.py) demonstrates a checkout-free change. Run it against a disposable local installation from the Flow checkout with the bootstrap token exported.

```sh
python3 examples/agent.py
```

The bootstrap token grants installation-wide administrative access. Use it for provisioning. For daily use, issue separate [repository-scoped tokens](docs/protocol.md) to each person and agent. Register people with `actor_type` set to `human`. Readers can fetch revisions and files over HTTP. Opening a CLI workspace requires write access. Only the bootstrap administrator can create repositories. Human administrators can create branches and approve integrations in their repositories. Give agents only reader or writer credentials.

Restrict database and object-store access to the server. Keep credentials out of source, logs, and workspaces. If exposing the service beyond loopback, use a trusted TLS proxy and enforce network and request limits. The server does not execute arbitrary repository scripts.

## Back up and restore

Keep PostgreSQL and the object store together. A local workspace may hold only a small part of history. Run the scripts below from the checkout on Linux with Docker Compose and `sha256sum`. Preserve the deployment configuration, .env, and software version separately. Keep the backup private and copy it to independent storage.

Stop all writers for the entire snapshot. If a command fails, isolate the partial backup and inspect the failure before continuing.

```sh
backup="$HOME/flow-backup-$(date +%s)"
docker compose stop server
sh scripts/backup.sh "$backup"
docker compose start server
```

Restore **only a trusted archive** into a separate, empty Compose project. Use the same Flow version, PostgreSQL major version, and deployment credentials. The checksums detect accidental damage. They do not authenticate the archive.

```sh
(
  set -eu
  export COMPOSE_PROJECT_NAME="flow-recovery-$(date +%s)"
  echo "Recovery project: $COMPOSE_PROJECT_NAME"
  export FLOW_PORT=13000
  docker compose build server
  docker compose up -d --wait db
  sh scripts/restore.sh "$backup"
  docker compose up -d --wait
  export FLOW_URL=http://127.0.0.1:13000
  restored="$(mktemp -d)/restored"
  flow open payments "$restored"
  cat "$restored/refunds.txt"
)
```

Record the recovery project name and verify branch tips, historical revisions, and representative binary and text file contents before directing clients to the new server. Keep the original deployment intact until verification succeeds. See [index recovery and cleanup](docs/data-model.md#rebuilding-and-cleanup).

## Build a portable release

On Linux x86-64 with GNU coreutils and tar, run `sh scripts/package.sh /path/to/empty-directory`. It builds both release binaries and places a compressed package and separate SHA-256 checksum in that directory. The package includes `INSTALL.md`, a Compose deployment using the bundled server binary, recovery scripts, and benchmark materials. The recipient needs a compatible glibc and libgcc. Verify the checksum in the download directory with `sha256sum -c flow-v1-linux-x86_64.tar.gz.sha256` before extracting a package from a trusted source.

## Development and verification

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo build --locked --workspace
FLOW_BIN=target/debug/flow python3 scripts/smoke.py
```

The smoke check uses the configured server and leaves a uniquely named test repository. For database tests use a **disposable** `DATABASE_URL`. Follow the [acceptance suite](tests/README.md) for concurrency and server restart checks. Use the [comparison harness](benchmarks/README.md) to measure Flow and Git on the same machine.

For a native server, provide an empty PostgreSQL 17 database in `DATABASE_URL`, a private durable directory in `FLOW_DATA`, and a strong `FLOW_TOKEN`. Run `cargo run --locked --bin flow-server`. Database migrations run on startup. `FLOW_BIND` defaults to `127.0.0.1:3000`. The unauthenticated `GET /health` endpoint probes database connectivity.

[Architecture](docs/architecture.md) · [Concurrency](docs/concurrency.md) · [Decisions](docs/decisions/) · [Roadmap](docs/roadmap.md) · [MIT license](LICENSE)
