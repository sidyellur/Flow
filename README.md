# Flow

**Version control built for people and AI agents working on the same code at the same time.**

## Quickstart

### Install with Homebrew

[Homebrew](https://brew.sh) installs the CLI on **Linux x86-64** (glibc 2.35+) and **Apple silicon Macs** (experimental). It verifies the prebuilt CLI, so you can skip the manual checkout and Rust toolchain.

```sh
brew tap sidyellur/flow https://github.com/sidyellur/Flow
brew install sidyellur/flow/flow-vcs
flow-vcs --version
```

Use **`flow-vcs`** for version control. The version output starts with `flow`. Homebrew’s `brew install flow` installs Meta’s JavaScript type checker. Both tools can coexist.

[Other installation options](#other-installation-options) · [Upgrade](docs/homebrew.md#upgrade) · [Uninstall](docs/homebrew.md#remove) · [Full Homebrew guide](docs/homebrew.md)

### Try Flow

Start outside any existing checkout in a [case-sensitive directory](docs/local.md#choose-a-working-directory). On macOS, use Disk Utility to create an **APFS (Case-sensitive)** volume or disk image, then change into it (for example, `cd /Volumes/FlowWork`). Homebrew can stay on your startup volume. Only Linux supports `flow-vcs monitor`.

This example creates a disposable local project. You can run it offline without Git, a server, a database or credentials. If you installed from a release archive or Cargo, use `flow` in place of `flow-vcs`.

```sh
cd "$(mktemp -d "$PWD/flow-demo.XXXXXXXX")" || exit
flow-vcs init
printf 'Hello, Flow!\n' > hello.txt
flow-vcs status
flow-vcs save "First draft"
flow-vcs submit
flow-vcs history
flow-vcs doctor
```

You should see `First draft` in the history and a verification summary from `doctor`.

The rest of this guide uses `flow`. Homebrew users can substitute `flow-vcs` or enable the short name for the current shell if it’s free.

```sh
if ! command -v flow >/dev/null 2>&1; then
  export PATH="$(brew --prefix sidyellur/flow/flow-vcs)/libexec:$PATH"
fi
```

### Other installation options

Both options install a program named `flow`. Check for an existing command with `command -v flow` first. If the name is taken, keep the executables in separate directories and use their full paths.

- **Prebuilt CLI** — Download the matching `linux-x86_64` or `macos-arm64` archive and its `.sha256` file from [GitHub Releases](https://github.com/sidyellur/Flow/releases). Run `shasum -a 256 -c ARCHIVE.tar.gz.sha256` with the actual filename, then extract the archive and follow `INSTALL.md`. The macOS build has no Apple Developer ID signature or notarization. If macOS blocks it, use the source install.
- **From source** — Install Rust 1.96 or newer with Cargo and a C compiler (on macOS, `xcode-select --install` provides the compiler). From an existing checkout use `cargo install --locked --path crates/flow-cli`. To install directly without a checkout, run the following commands.

```sh
cargo install --locked --git https://github.com/sidyellur/Flow flow-cli
export PATH="$HOME/.cargo/bin:$PATH"
flow --version
```

The PATH change lasts for this shell. Add the export to `~/.zshrc` or `~/.bashrc` to keep it for future sessions.

## Why Flow

Git assumes a few people who each copy the whole repository and merge now and then. With dozens of agents working in parallel, that becomes a clone per agent and a constant cycle of fetch, rebase and retry. Flow builds the coordination into the tool:

- **Save without stepping on anyone.** Each person or agent works in an isolated workspace. `flow save` records an immutable revision there and never moves the shared branch.
- **Submit and let Flow merge.** `flow submit` integrates saved work against the latest state of the target branch, one submission at a time. Compatible edits combine. On a conflict nothing lands and both versions are kept.
- **No checkout needed for agents.** On a shared server, an agent can read a few files and submit a change over HTTP without copying the repository.
- **People stay in control.** Repositories have roles, optional review before integration, protected paths, and credentials that tell people and agents apart.

```text
                 ┌── workspace A ── save ── submit ──┐
main @ r1 ──────┤                                   ├── main @ r3
                 └── workspace B ── save ── submit ──┘
```

| | Local | Shared server |
| --- | --- | --- |
| **For** | One person, offline | Teams and many agents |
| **Needs** | The `flow` binary | Flow server and PostgreSQL |
| **History lives** | In `.flow/` inside the project | On the server |

Flow is written in Rust and self-hosted. It uses its own storage and protocol, merges deterministically with no AI service, and can [import and export Git history](docs/git.md).

[Hybrid teams](docs/hybrid.md) · [Agent credentials and activity](docs/coordination.md) · [Multi-user benchmarks](benchmarks/HYBRID.md) · [Local guide](docs/local.md) · [Filesystem monitoring](docs/monitor.md) · [Git import and export](docs/git.md) · [Backups](docs/recovery.md) · [Server setup](#server-setup) · [Agent API](docs/protocol.md) · [Local benchmarks](benchmarks/MONITOR.md) · [Server benchmarks](benchmarks/RESULTS.md)

**Flow 0.5.1 is experimental.** Keep your original history and independent backups while evaluating it. Both modes preserve file contents, executable bits and safe relative symlinks. Both require a case-sensitive working tree, a single writer per checkout, and a maximum file size of 128 MiB.

Linux saves reuse unchanged tracked files when the index is safe to use. Large batches of new files go directly into compressed packs. Run `flow pack` to compact a local project manually. Once packed, use Flow 0.3 or later for that repository. See [compatibility and storage](docs/local.md#compact-a-local-project).

For repeated edits in a local Linux checkout, use `flow monitor start` once and then save as usual. Check progress with `flow monitor status` and stop with `flow monitor stop`. For memory-mapped writes or external filesystem updates, use `flow save --verify "message"` or set `FLOW_NO_MONITOR=1` for the session. Both bypass the watcher and metadata hints. [Read the limits](docs/monitor.md#when-to-use-a-full-read) and [compare everyday edits with Git](benchmarks/MONITOR.md).

## Choose a workflow

| Goal | Commands |
| --- | --- |
| Work offline in the current folder | `flow init`, then `flow save "Message"` |
| Try a copy of a Git project | `flow import ./project ./project-flow` |
| Export saved history to a new Git directory | `flow export --git ../project-git` |
| Compact an existing local store | `flow pack` |
| Verify and protect local history | `flow doctor`, `flow backup ../project.flowbackup` |
| Recover into a fresh directory | `flow recover ../project.flowbackup ../restored` |
| Recover a deleted workspace | `flow timeline`, `flow workspace recover NAME` |
| Connect the active local workspace to a shared server | `flow connect REPO`, `flow sync --server`, `flow submit --server` |
| Use the original server-only workflow | `flow init REPO` or `flow open REPO` |

Git exchange uses the installed Git executable for a one-time transfer of supported branch histories. Keep the source intact. Tags, submodules, uncommitted work, and continuous Git remote sync are outside this release. Read the [Git guide](docs/git.md) before importing. Explicit server exchange transfers [file snapshots](docs/local.md#connect-one-workspace-to-a-shared-flow-server).

## Hybrid work for teams

Give each human or agent [its own credential](docs/coordination.md). With an existing repository, set `FLOW_URL` and `FLOW_TOKEN` and use one directory per concurrent writer.

```sh
flow open shop refunds --hybrid --workspace ana-refunds --task "Check refunds"
cd refunds
# Edit files.
flow save "Check amount"       # local and usable offline
flow checkpoint                # copy the saved snapshot to this server workspace
flow submit --server           # request publication to the shared branch
```

For automatic checkpoints use `flow replicate start`. Add `--activity` to announce task and path names, including unsaved paths. `flow activity` reports possible overlaps. The [hybrid guide](docs/hybrid.md) explains review, retry, recovery on another machine and the limits of snapshot replication. Patch-producing agents can skip checkout entirely with the [HTTP API](docs/protocol.md).

## Server setup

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
| `flow init REPO [DIR]` | Create a shared repository. With no arguments, initialize the current directory locally. |
| `flow open REPO [DIR]` | Open an existing project as a writer or administrator. Add `--branch NAME` or repeat `--sparse PATH` for selected files or directories. |
| `flow start "Task description"` | Start a new workspace at the latest target after integration, or continue from your saved work while integration is pending. Use `--branch main` for the latest main. |
| `flow status` | Inspect edits and compare workspace and target state. |
| `flow save "Message"` | Save changes to tracked files, deletions, and new unignored files as an immutable server revision. |
| `flow submit` | Integrate into the target branch or return a conflict, policy failure, or review request. Run `flow sync` to bring other integrated edits into your workspace. |

**Check your files before saving.** Keep credentials outside the workspace. The server tracks file bytes and paths up to 128 MiB per file. File ownership and empty directories are omitted. Use a case-sensitive filesystem. See the [storage model and path rules](docs/data-model.md).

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
- After an interrupted local switch or restore, run `flow status` to finish recovery. Preserve the entire working directory, including `.flow/`, if recovery reports a conflict. See [interrupted checkouts](docs/recovery.md#interrupted-checkouts). For server checkouts and older local versions, inspect `.flow/recovery-*` and compare a clean checkout before replacing anything.

## Agents and permissions

Use `flow status --json` for automation or operate directly through the [HTTP API](docs/protocol.md). The [Python example](examples/agent.py) demonstrates a checkout-free change. Run it against a disposable local installation from the Flow checkout with the bootstrap token exported.

```sh
python3 examples/agent.py
```

The bootstrap token grants installation-wide administrative access. Use it for provisioning. For daily use, issue separate [repository-scoped tokens](docs/protocol.md) to each person and agent. Register people with `actor_type` set to `human`. Readers can fetch revisions and files over HTTP. Opening a CLI workspace requires write access. Only the bootstrap administrator can create repositories. Human administrators can create branches and approve integrations in their repositories. Give agents only reader or writer credentials.

The Flow client connects directly to HTTP and loopback endpoints. Only remote HTTPS requests use environment proxy settings. Use HTTPS outside the local machine. If an earlier client accessed a plain HTTP endpoint through an untrusted proxy, rotate the affected credentials. The client limits response bodies to 128 MiB for files and blobs, 32 MiB for JSON results and 4 MiB for errors.

Restrict database and object-store access to the server. Keep credentials out of source, logs, and workspaces. If exposing the service beyond loopback, use a trusted TLS proxy and enforce network and request limits. The server does not execute arbitrary repository scripts.

## Back up and restore

For local repositories, see [local backup and recovery](docs/recovery.md). The following procedure covers the shared server.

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

On Linux x86-64 with GNU coreutils and tar, run `sh scripts/package.sh /path/to/empty-directory`. It builds both release binaries and places a compressed package and separate SHA-256 checksum in that directory. The package includes `INSTALL.md`, a Compose deployment using the bundled server binary, recovery scripts, and benchmark materials. The recipient needs a compatible glibc and libgcc. Verify the checksum in the download directory with `sha256sum -c flow-0.5.1-linux-x86_64.tar.gz.sha256` before extracting a package from a trusted source.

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
