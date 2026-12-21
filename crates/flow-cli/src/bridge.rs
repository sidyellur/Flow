//! Offline, one-shot Git exchange. Git only operates in a disposable bare
//! mirror or in a new repository. Flow owns all data after import.
use crate::working;
use anyhow::{bail, ensure, Context, Result};
use flow_core::{validate_path, MAX_BLOB_BYTES};
use flow_local::{Entry, Revision, Store, Tree, Workspace, EXECUTABLE, REGULAR, SYMLINK};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fs,
    io::{BufRead, BufReader, BufWriter, Read, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio},
    str,
};
use tempfile::TempDir;

// No ambient Git directory, gitconfig, aliases, hooks, credential helpers,
// templates, replacement refs or lazy fetch. Never invoke a shell ourselves.
fn git(root: &Path, args: &[&str]) -> Result<Command> {
    let mut cmd = Command::new("git");
    let path = env::var_os("PATH").context("Git required on PATH for import and export")?;
    cmd.current_dir(root)
        .env_clear()
        .env(
            "PATH",
            env::join_paths(env::split_paths(&path).filter(|p| p.is_absolute()))?,
        )
        .env("GIT_CEILING_DIRECTORIES", root.parent().unwrap_or(root))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "")
        .stdin(Stdio::null())
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "credential.helper=",
            "-c",
            "transfer.fsckObjects=true",
            "-c",
            "http.followRedirects=false",
        ])
        .args(args);
    Ok(cmd)
}

fn checked(output: Output) -> Result<Vec<u8>> {
    ensure!(
        output.status.success(),
        "Git failed. {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

fn run(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    checked(
        git(root, args)?
            .output()
            .context("Git required on PATH for import and export")?,
    )
}

// Persistent, length-framed plumbing avoids a subprocess per file. Terminate
// and reap the process even when validation fails in the middle of a stream.
struct Pipe {
    child: Child,
    input: BufWriter<ChildStdin>,
    output: BufReader<ChildStdout>,
}
impl Pipe {
    fn open(root: &Path, args: &[&str]) -> Result<Self> {
        let mut child = git(root, args)?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self {
            input: BufWriter::new(child.stdin.take().unwrap()),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        })
    }

    fn line(&mut self) -> Result<String> {
        self.input.flush()?;
        let mut line = String::new();
        self.output.read_line(&mut line)?;
        ensure!(line.ends_with('\n'), "Git closed its object stream early");
        line.pop();
        Ok(line)
    }

    fn read_object(&mut self, oid: &str, kind: &str) -> Result<Vec<u8>> {
        check_oid(oid)?;
        writeln!(self.input, "{oid}")?;
        let line = self.line()?;
        let size: usize = line
            .strip_prefix(&format!("{oid} {kind} "))
            .with_context(|| format!("missing or invalid Git {kind} {oid}"))?
            .parse()?;
        ensure!(size <= MAX_BLOB_BYTES, "Git {kind} {oid} exceeds 128 MiB");
        let mut bytes = vec![0; size + 1];
        self.output.read_exact(&mut bytes)?;
        ensure!(bytes.pop() == Some(b'\n'), "truncated Git object");
        Ok(bytes)
    }

    fn finish(mut self) -> Result<()> {
        self.input.flush()?;
        // The pipes left open here use explicit end markers.
        ensure!(
            self.child.wait()?.success(),
            "Git failed to finish writing objects"
        );
        Ok(())
    }
}
impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn check_oid(id: &str) -> Result<()> {
    ensure!(
        matches!(id.len(), 40 | 64) && id.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid Git object ID"
    );
    Ok(())
}

// Stage on the destination filesystem. Don't expose partial repositories or
// touch an existing destination, even when the requested name is a symlink.
fn staged(dir: &Path, build: impl FnOnce(&Path) -> Result<Value>) -> Result<Value> {
    let absent = || {
        ensure!(
            matches!(fs::symlink_metadata(dir), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
            "Choose a new directory. Cannot create {}",
            dir.display()
        );
        Ok::<_, anyhow::Error>(())
    };
    absent()?;
    let parent = dir.parent().context("missing destination parent")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let parent = parent.canonicalize()?;
    let destination = parent.join(dir.file_name().context("choose a directory name")?);
    for ancestor in parent.ancestors() {
        let git = ancestor.join(".git");
        ensure!(
            ancestor.join(".flow").symlink_metadata().is_err()
                && !git.is_file()
                && !git.is_symlink()
                && !git.join("HEAD").exists(),
            "Choose a new directory outside existing checkouts, for example ../project-copy"
        );
    }
    ensure!(
        !destination
            .components()
            .filter_map(|p| p.as_os_str().to_str())
            .any(|p| p.eq_ignore_ascii_case(".git") || p.eq_ignore_ascii_case(".flow")),
        "Choose a directory outside repository metadata"
    );
    flow_local::require_case_sensitive(&parent)?;
    let stage = TempDir::with_prefix_in(".flow-exchange-", &parent)?;
    let repo = stage.path().join("result");
    fs::create_dir(&repo)?;
    let result = build(&repo)?;
    absent()?;
    ensure!(
        destination.symlink_metadata().is_err(),
        "destination appeared during exchange"
    );
    fs::rename(repo, destination)?;
    Ok(result)
}

fn clone_source(source: &str, root: &Path) -> Result<()> {
    let mut cmd = git(
        root,
        &[
            // ls-tree normalizes historical modes such as 100664 to 100644.
            // Require canonical modes on the wire before losing that distinction.
            "-c",
            "fetch.fsck.badFilemode=error",
            "-c",
            "fetch.fsck.zeroPaddedFilemode=error",
            "clone",
            "--bare",
            "--quiet",
            "--no-local",
            "--template=",
            "--no-tags",
            "--reject-shallow",
            "--no-recurse-submodules",
            "--",
        ],
    )?;
    if let Some(rest) = source.strip_prefix("https://") {
        let host = rest.split('/').next().unwrap_or_default();
        ensure!(
            !host.is_empty()
                && !host.contains(['@', '%'])
                && !rest.contains(['\\', '?', '#'])
                && !rest.chars().any(|c| c.is_control() || c.is_whitespace()),
            "Use an HTTPS repository URL without embedded credentials, query, or fragment"
        );
        for var in ["HTTPS_PROXY", "https_proxy", "NO_PROXY", "no_proxy"] {
            if let Some(value) = env::var_os(var) {
                cmd.env(var, value);
            }
        }
        cmd.env("GIT_ALLOW_PROTOCOL", "https").arg(source);
    } else {
        let path = Path::new(source);
        ensure!(
            path.is_dir(),
            "Use a local Git directory or public https:// repository URL"
        );
        cmd.env("GIT_ALLOW_PROTOCOL", "file")
            .arg(path.canonicalize()?);
    }
    checked(
        cmd.arg("mirror")
            .output()
            .context("Git required on PATH for import and export")?,
    )?;
    Ok(())
}

struct Commit {
    tree: String,
    parents: Vec<String>,
    author: String,
    timestamp: i64,
    message: String,
}

fn parse_commit(raw: &[u8]) -> Result<Commit> {
    // A commit can end immediately after the last header, with no separator.
    let (headers, message) = match raw.windows(2).position(|p| p == b"\n\n") {
        Some(end) => (&raw[..end], &raw[end + 2..]),
        None => (raw, &[][..]),
    };
    let headers = String::from_utf8_lossy(headers);
    let mut lines = headers.lines();
    let tree = lines
        .next()
        .and_then(|line| line.strip_prefix("tree "))
        .context("missing Git tree header")?;
    check_oid(tree)?;
    // Git recognizes only the contiguous parent block following the tree.
    // A later "parent " header is opaque metadata, not an ancestry edge.
    let parents = lines
        .clone()
        .map_while(|line| line.strip_prefix("parent "))
        .map(str::to_owned)
        .collect();
    let author = lines
        .find_map(|line| line.strip_prefix("author "))
        .context("missing Git author header")?;
    let (author, _) = author.rsplit_once(' ').context("missing Git time zone")?;
    let (author, timestamp) = author.rsplit_once(' ').context("missing Git timestamp")?;
    Ok(Commit {
        tree: tree.to_owned(),
        parents,
        author: author.to_owned(),
        timestamp: timestamp.parse()?,
        message: String::from_utf8_lossy(message).into_owned(),
    })
}

fn import_tree(
    store: &Store,
    mirror: &Path,
    oid: &str,
    objects: &mut Pipe,
    blobs: &mut HashMap<String, String>,
) -> Result<Tree> {
    let mut tree = Tree::new();
    let listing = run(mirror, &["ls-tree", "-rtz", "--full-tree", oid])?;
    let mut dirs = vec![];
    for line in str::from_utf8(&listing)
        .context("Git paths must be UTF-8")?
        .split_terminator('\0')
    {
        let (header, path) = line.split_once('\t').context("invalid Git tree entry")?;
        validate_path(path)
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("unsupported Git path {path:?}"))?;
        let mut fields = header.split(' ');
        let mode = u32::from_str_radix(fields.next().unwrap_or_default(), 8)?;
        if mode == 0o40000 {
            dirs.push(format!("{path}/"));
            continue;
        }
        ensure!(
            matches!(mode, REGULAR | EXECUTABLE | SYMLINK) && fields.next() == Some("blob"),
            "unsupported Git mode {mode:o} at {path}. Submodules cannot be imported"
        );
        let git_id = fields.next().context("missing Git blob ID")?;
        let hash = if let Some(hash) = blobs.get(git_id) {
            hash.clone()
        } else {
            let hash = store.put_blob(&objects.read_object(git_id, "blob")?)?;
            blobs.insert(git_id.to_owned(), hash.clone());
            hash
        };
        ensure!(
            tree.insert(path.to_owned(), Entry { hash, mode }).is_none(),
            "duplicate path at {path}"
        );
    }
    for prefix in dirs {
        ensure!(
            tree.range(prefix.clone()..)
                .next()
                .is_some_and(|(p, _)| p.starts_with(&prefix)),
            "cannot represent empty Git directory {prefix}"
        );
    }
    working::check_snapshot(store, &tree)?;
    Ok(tree)
}

pub fn import(source: &str, dir: &Path) -> Result<Value> {
    staged(dir, |root| {
        let sandbox = root.parent().unwrap();
        clone_source(source, sandbox)?;
        let mirror = sandbox.join("mirror");
        let refs = String::from_utf8(run(
            &mirror,
            &[
                "for-each-ref",
                "--format=%(refname:strip=2) %(objectname)",
                "refs/heads/",
            ],
        )?)?;
        ensure!(!refs.is_empty(), "No Git branches with commits to import");
        let branch = String::from_utf8(
            run(&mirror, &["symbolic-ref", "HEAD"]).context("Git HEAD must name a branch")?,
        )?;
        let branch = branch
            .trim_end()
            .strip_prefix("refs/heads/")
            .context("invalid Git HEAD")?;
        let mut store = Store::init(root)?;
        let mut objects = Pipe::open(&mirror, &["cat-file", "--batch"])?;
        let mut blobs = HashMap::new();
        let mut revisions = HashMap::<String, String>::new();
        let ids = String::from_utf8(run(
            &mirror,
            &["rev-list", "--topo-order", "--reverse", "--branches"],
        )?)?;
        for id in ids.lines() {
            let raw = objects.read_object(id, "commit")?;
            let commit = parse_commit(&raw)?;
            let parents = commit
                .parents
                .iter()
                .map(|p| {
                    revisions
                        .get(p)
                        .cloned()
                        .with_context(|| format!("missing Git parent {p}"))
                })
                .collect::<Result<Vec<_>>>()?;
            let tree = import_tree(&store, &mirror, &commit.tree, &mut objects, &mut blobs)
                .with_context(|| format!("cannot import Git commit {id}"))?;
            let imported = store.put_revision(&Revision {
                parents,
                tree,
                author: commit.author,
                timestamp: commit.timestamp,
                message: commit.message,
                git: Some(store.put_blob(&raw)?),
            })?;
            revisions.insert(id.to_owned(), imported);
        }
        store.state.branches.clear();
        for line in refs.lines() {
            let (name, oid) = line.split_once(' ').context("invalid Git branch")?;
            let id = revisions.get(oid).context("unresolved Git branch")?;
            store.state.branches.insert(name.to_owned(), id.clone());
        }
        let head = store
            .state
            .branches
            .get(branch)
            .context("Git HEAD must point to a branch with commits")?
            .clone();
        store.state.workspaces.insert(
            "default".into(),
            Workspace {
                branch: branch.to_owned(),
                head: head.clone(),
            },
        );
        store.persist("Import Git history")?;
        working::checkout(&store, &Tree::new(), &store.revision(&head)?.tree)?;
        Ok(
            json!({"directory":dir,"commits":revisions.len(),"branch":branch,"head":head,"branches":store.state.branches}),
        )
    })
}

// Collect IDs in parent-first order. Avoid recursion in long histories and
// keep at most one decoded snapshot in memory during the traversal.
#[derive(Default)]
struct History {
    seen: HashSet<String>,
    order: Vec<String>,
    sha256: Option<bool>,
}
impl History {
    fn visit(&mut self, store: &Store, head: &str) -> Result<()> {
        let mut stack = vec![(head.to_owned(), false)];
        while let Some((id, expanded)) = stack.pop() {
            if expanded {
                self.order.push(id);
            } else if self.seen.insert(id.clone()) {
                let rev = store.revision(&id)?;
                if self.sha256.is_none() {
                    if let Some(blob) = &rev.git {
                        self.sha256 = Some(parse_commit(&store.blob(blob)?)?.tree.len() == 64);
                    }
                }
                stack.push((id, true));
                stack.extend(rev.parents.into_iter().map(|p| (p, false)));
            }
        }
        Ok(())
    }
}

struct Writer {
    // fast-import is used for blobs only. No paths, messages or refs ever
    // appear in its commands. Git mktree sorts names and builds tree objects.
    blobs: Pipe,
    trees: Pipe,
    ids: HashMap<String, String>,
}
impl Writer {
    fn new(root: &Path) -> Result<Self> {
        Ok(Self {
            blobs: Pipe::open(root, &["fast-import", "--quiet", "--done"])?,
            trees: Pipe::open(root, &["mktree", "--batch", "-z", "--missing"])?,
            ids: HashMap::new(),
        })
    }

    fn blob(&mut self, store: &Store, hash: &str) -> Result<&str> {
        if !self.ids.contains_key(hash) {
            let bytes = store.blob(hash)?;
            let n = self.ids.len() + 1;
            write!(self.blobs.input, "blob\nmark :{n}\ndata {}\n", bytes.len())?;
            self.blobs.input.write_all(&bytes)?;
            writeln!(self.blobs.input, "\nget-mark :{n}")?;
            let id = self.blobs.line()?;
            check_oid(&id)?;
            self.ids.insert(hash.into(), id);
        }
        Ok(&self.ids[hash])
    }

    fn tree(&mut self, store: &Store, tree: &Tree) -> Result<String> {
        working::check_snapshot(store, tree)?;
        let mut dirs = BTreeMap::from([("", String::new())]);
        for (path, entry) in tree {
            let oid = self.blob(store, &entry.hash)?;
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
            dirs.entry(parent)
                .or_default()
                .push_str(&format!("{:o} blob {oid}\t{name}\0", entry.mode));
        }
        // In reverse lexical order every child precedes its own parent.
        while let Some((path, entries)) = dirs.pop_last() {
            write!(self.trees.input, "{entries}\0")?;
            let oid = self.trees.line()?;
            check_oid(&oid)?;
            if path.is_empty() {
                return Ok(oid);
            }
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
            dirs.entry(parent)
                .or_default()
                .push_str(&format!("040000 tree {oid}\t{name}\0"));
        }
        bail!("missing root tree")
    }
}

pub(crate) fn valid_author(author: &str) -> bool {
    let name = author.trim();
    if name.is_empty() || author.chars().any(char::is_control) {
        return false;
    }
    if !name.contains(['<', '>']) {
        return true;
    }
    let Some((person, address)) = name.strip_suffix('>').and_then(|s| s.rsplit_once(" <")) else {
        return false;
    };
    !person.contains(['<', '>'])
        && !address.is_empty()
        && !address.contains(['<', '>'])
        && !address.chars().any(char::is_whitespace)
}

fn export_identity(author: &str) -> String {
    let name = author.trim();
    if valid_author(author) && name.ends_with('>') {
        return name.to_owned();
    }
    // Older native saves could contain unmatched brackets. Keep their text
    // as a display name, never as Git syntax. Leave stored history untouched.
    let display = name.replace(['<', '>'], "");
    let display = display.trim();
    let display = if display.is_empty() { "local" } else { display };
    format!("{display} <flow@localhost>")
}

fn commit_bytes(store: &Store, rev: &Revision, tree: &str, parents: &[String]) -> Result<Vec<u8>> {
    if let Some(id) = &rev.git {
        let bytes = store.blob(id)?;
        let original = parse_commit(&bytes)?;
        ensure!(
            original.tree == tree
                && original.parents == parents
                && original.author == rev.author
                && original.timestamp == rev.timestamp
                && original.message == rev.message,
            "Git commit no longer matches the saved revision"
        );
        return Ok(bytes);
    }

    ensure!(
        !rev.author.chars().any(char::is_control) && !rev.message.contains('\0'),
        "invalid Git author or message"
    );
    let identity = export_identity(&rev.author);
    let mut bytes = format!("tree {tree}\n");
    for id in parents {
        bytes.push_str(&format!("parent {id}\n"));
    }
    let signature = format!("{identity} {} +0000", rev.timestamp);
    bytes.push_str(&format!(
        "author {signature}\ncommitter {signature}\n\n{}",
        rev.message
    ));
    Ok(bytes.into_bytes())
}

fn write_commit(root: &Path, bytes: &[u8]) -> Result<String> {
    let mut child = git(root, &["hash-object", "-w", "-t", "commit", "--stdin"])?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let write = child.stdin.take().unwrap().write_all(bytes);
    let output = checked(child.wait_with_output()?)?;
    write?;
    let id = str::from_utf8(&output)?.trim();
    check_oid(id)?;
    Ok(id.to_owned())
}

pub fn export(store: &Store, dir: &Path) -> Result<Value> {
    staged(dir, |root| {
        let state = &store.state;
        let active = &state.workspaces[&state.active];
        let mut branch = active.branch.clone();
        let mut branches = state.branches.clone();
        if crate::reconcile::contains(store, &active.head, &branches[&branch])? {
            branches.insert(branch.clone(), active.head.clone());
        }
        let mut history = History::default();
        for id in branches.values() {
            history.visit(store, id)?;
        }
        // Preserve unmerged work without overwriting an existing branch.
        let mut extra = BTreeMap::new();
        let mut next = 0;
        for (name, ws) in &state.workspaces {
            if !history.seen.contains(&ws.head) {
                let free = loop {
                    next += 1;
                    let candidate = format!("flow-workspace-{next}");
                    let prefix = format!("{candidate}/");
                    if !branches
                        .keys()
                        .any(|b| b == &candidate || b.starts_with(&prefix))
                    {
                        break candidate;
                    }
                };
                if name == &state.active {
                    branch.clone_from(&free);
                }
                extra.insert(name, free.clone());
                branches.insert(free, ws.head.clone());
                history.visit(store, &ws.head)?;
            }
        }
        let format = if history.sha256.unwrap_or(false) {
            "--object-format=sha256"
        } else {
            "--object-format=sha1"
        };
        run(root, &["init", "--quiet", "--template=", format, "."])?;
        let mut writer = Writer::new(root)?;
        let mut ids = HashMap::<String, String>::new();
        for id in history.order {
            let rev = store.revision(&id)?;
            let tree = writer.tree(store, &rev.tree)?;
            let parents = rev
                .parents
                .iter()
                .map(|p| ids.get(p).cloned().context("missing exported parent"))
                .collect::<Result<Vec<_>>>()?;
            let bytes = commit_bytes(store, &rev, &tree, &parents)?;
            ids.insert(id, write_commit(root, &bytes)?);
        }
        writeln!(writer.blobs.input, "done")?;
        writer.blobs.finish()?;
        drop(writer.trees);
        for (name, id) in &mut branches {
            *id = ids.get(id).context("missing exported branch head")?.clone();
            run(root, &["update-ref", &format!("refs/heads/{name}"), id])
                .with_context(|| format!("cannot create Git branch {name:?}"))?;
        }
        run(
            root,
            &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")],
        )?;
        run(root, &["fsck", "--connectivity-only", "--no-dangling"])?;
        run(root, &["read-tree", "--reset", "-u", "HEAD"])?;
        Ok(
            json!({"directory":dir,"commits":ids.len(),"branch":branch,"head":branches[&branch],
                  "branches":branches,"workspace_branches":extra}),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_legacy_native_author_without_changing_the_revision() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::init(dir.path())?;
        let mut rev = store.revision(&store.state.branches["main"])?;
        rev.author = "Bob <bob@example.org".into();
        rev.timestamp = 123;
        let id = store.put_revision(&rev)?;
        let raw = commit_bytes(&store, &store.revision(&id)?, &"1".repeat(40), &[])?;
        let raw = str::from_utf8(&raw)?;
        for field in ["author", "committer"] {
            assert!(raw.contains(&format!(
                "\n{field} Bob bob@example.org <flow@localhost> 123 +0000\n"
            )));
        }
        assert_eq!(store.revision(&id)?, rev);
        assert_eq!(export_identity("<>"), "local <flow@localhost>");
        Ok(())
    }
}
