# Move a project between Git and Flow

Use `flow import` to try Flow on a separate copy of a Git project's history. Use `flow export --git` to produce an independent Git repository you can inspect with normal Git tools. The source stays in place. These are one-time transfers of saved history. There is no ongoing sync or automatic push.

Git must be on `PATH` for these two commands. Ordinary local Flow operations work without Git, a server, or an internet connection. Use a current, patched Git release. The test suite exercises Git 2.47 and 2.56 on Linux.

## Check a round trip first

Start in a directory containing a Git repository called `project`. Both destinations must be **new names** in existing, writable directories outside any existing Git or Flow checkout. Even empty destinations and dangling symlinks are refused. Flow builds each copy in a temporary directory on the destination filesystem and publishes it after validation.

```sh
git -C project status --short
git -C project branch
flow import ./project ./project-flow
(
  cd project-flow || exit 1
  flow status
  flow branch
  flow history --limit 5
  flow export --git ../project-check
)
git -C project-check fsck --strict
git -C project-check status --short
git -C project show-ref --heads > original-heads
git -C project-check show-ref --heads > exported-heads
diff -u original-heads exported-heads
```

Before any new Flow saves, expect the two branch lists and commit IDs to match. Keep the original repository and your backups. Import reads commits from local branches. Staged changes, working edits and untracked files stay in the source. If you want remote branches from a local clone, first create local branches for those tips in Git.

`flow import SOURCE` defaults to `<repository>-flow` under the current directory. For a public remote, use its canonical HTTPS clone URL, for example `flow import https://github.com/octocat/Hello-World.git hello-flow`. Redirects, embedded credentials, URL queries, SSH, Git protocol URLs, and custom remote helpers are disabled. For private repositories, use an existing local Git clone.

## Save in Flow and export

```sh
cd project-flow
export FLOW_AUTHOR='Taylor Reed <taylor@example.org>'
printf '%s\n' 'Testing a local change' > experiment.txt
flow status
flow save 'Add an experiment'
flow export --git ../project-edited
git -C ../project-edited log -2 --format=fuller
```

Review `flow status` before saving. Flow uses its own ignore rules. Git's `.gitignore` does not configure Flow. Export reads saved revisions, so any edits after the last save remain local. New Flow revisions become Git commits with the recorded time in UTC. The author is also the committer. Set `FLOW_AUTHOR` to a plain name or `Name <email>`. Flow rejects malformed identities before recording a local revision. A plain name receives the address `flow@localhost`. For older local saves with malformed angle brackets, export removes the brackets and uses that fallback address without changing the saved revision.

* All named branch histories are exported. If the active workspace has advanced its target, the copy's target branch fast-forwards to that saved head. The Flow branch itself stays unchanged. If the workspace is behind its target, the copy keeps the newer target.
* Saved workspace tips that would otherwise be unreachable get additional Git branches named `flow-workspace-N`. The command reports the mapping. Check these branches before publishing a copy because they can contain private work in progress.
* Use `--json` for automation. Both commands report `directory`, `commits`, `branch`, `head` and `branches`. IDs belong to the destination system. Export also reports `workspace_branches`. For the operation timeline and complete workspace state, use a [Flow backup](recovery.md).

## What travels

Flow imports commits reachable from `refs/heads/*` and opens the default branch in workspace `default`. Each supported commit retains its ordered parents, file contents, Unix executable bits, relative symlinks and original Git commit bytes. Export checks the reconstructed tree and parent IDs before reusing those bytes. This preserves original Git IDs, including different author and committer dates, time zones and signature headers. Flow does not verify signatures. Flow's own IDs differ. The CLI displays non-UTF-8 commit text with replacement characters.

Flow reads parents from the contiguous block immediately after the Git tree header. A later `parent` header stays in the original commit bytes and adds no ancestry. Commits ending at the last header have an empty message. If a project was imported by Flow 0.4.0 or earlier and contains a misplaced `parent` header, back up local work and reimport the original Git repository into a new directory before merging. Upgrading the CLI leaves previously imported ancestry unchanged.

A fresh Flow repository exports to SHA-1 Git. Imported Git history retains its SHA-1 or SHA-256 object format. Tags, notes, stashes, reflogs, remote-tracking refs, hooks, remotes, Git configuration and the index are outside the exchange. Git LFS pointer files remain pointers. Flow reads repository blob bytes directly. The exported Git working tree follows standard in-tree Git attributes such as line endings. No external filters or hooks are installed.

## When a transfer stops

* Use a full repository with commits and a branch selected as HEAD. Empty repositories, shallow histories, submodule entries and explicit empty subdirectories are unsupported. Check every branch's history, including old revisions.
* Git can display a historical file mode such as `100664` as `100644`. Rebuilding that tree would change its Git ID. Flow rejects the import with a `badFilemode` or `zeroPaddedFilemode` error. Check the original repository with `git fsck --strict`. If Flow 0.4.0 or earlier already imported such trees, keep the original Git repository. The older Flow copy lacks the raw modes needed to reproduce those Git IDs.
* File paths and branch names must be UTF-8 and meet Flow's [path rules](../crates/flow-core/src/validation.rs). Names such as `.flow` and `.git` are reserved. Export also requires valid, noncolliding Git branch names. Individual blobs and raw commit payloads are limited to 128 MiB.
* Use a case-sensitive Unix filesystem for symlinks and executable bits. Flow checks historical link graphs and rejects cycles, absolute targets and escapes from the checkout.
* Use trusted sources and leave space for a full copy plus temporary objects. Import uses a temporary bare clone with no recursive submodule fetch. Git runs with isolated configuration, disabled credential prompts and a restricted transport. As with any repository, review code and build scripts before running them.
