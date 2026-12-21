//! A hybrid checkout is an ordinary local repository. Only explicit replication
//! touches the server. A link pairs two immutable snapshots, so changes between
//! checkpoints can be batched without scanning the working directory.
use crate::{offline, reconcile, working, Cli};
use anyhow::{ensure, Context, Result};
use flow_client::{ApiError, Repository};
use flow_core::{
    validate_name, validate_path, CreateWorkspace, Patch, Save, Submit, SyncRequest, Workspace,
};
use flow_local::{Entry, Store, Tree};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashSet, fs, path::Path};

const FILE: &str = "hybrid-v1.json";

pub struct Config<'a> {
    pub repo: &'a str,
    pub branch: &'a str,
    pub workspace: &'a str,
    pub task: &'a str,
    pub task_provided: bool,
    pub paths: &'a [String],
    pub resume: bool,
}

// Machine-specific metadata, outside the operation graph and backups. Tokens
// are supplied at request time only, and only for the originally linked URL.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    pub url: String,
    pub repo: String,
    pub branch: String,
    pub workspace: String,
    pub local_workspace: String,
    pub task: String,
    pub paths: Vec<String>,
    pub local: String,
    pub remote: String,
    pub base: String,
    owner: String,
    nonce: String,
    integrated: bool,
    // Connecting populated local history to an empty server has no paired
    // local snapshot yet. The first checkpoint is relative to an empty tree.
    seed: bool,
    // The exact saved revision whose receipt may be in flight. Even after
    // another local save we can replay the original request byte for byte.
    pending: Option<String>,
    // Reuse a pending review until its target moves.
    review_target: Option<String>,
    // The local operation HEAD is the commit point for a sync. If publication
    // was interrupted, resolve the pair against the same HEAD as checkout.
    #[serde(skip_serializing_if = "Option::is_none")]
    publication: Option<Publication>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Publication {
    head: String,
    local: String,
    remote: String,
    integrated: bool,
}

pub fn load(store: &Store) -> Result<Option<Link>> {
    let Some(mut link) = offline::cached::<Link>(store, FILE)? else {
        return Ok(None);
    };
    if let Some(next) = link.publication.take() {
        if let Some(ws) = store.state.workspaces.get(&link.local_workspace) {
            if reconcile::contains(store, &ws.head, &next.head)? {
                link.local = next.local;
                link.remote = next.remote;
                link.integrated = next.integrated;
                link.pending = None;
                link.seed = false;
                link.review_target = None;
            }
        }
    }
    Ok(Some(link))
}

impl Link {
    pub fn same_checkout(&self, other: &Link) -> bool {
        self.nonce == other.nonce
            && self.url == other.url
            && self.repo == other.repo
            && self.workspace == other.workspace
            && self.owner == other.owner
            && self.base == other.base
            && self.branch == other.branch
            && self.local_workspace == other.local_workspace
            && self.paths == other.paths
    }

    pub fn status(&self, store: &Store) -> Result<Value> {
        let head = store
            .state
            .workspaces
            .get(&self.local_workspace)
            .map(|w| &w.head);
        let state = if self.seed || head != Some(&self.local) {
            "saved"
        } else if self.integrated {
            "integrated"
        } else {
            "synced"
        };
        Ok(
            json!({"repo": self.repo, "branch": self.branch, "workspace": self.workspace,
            "local_workspace": self.local_workspace, "task": self.task, "paths": self.paths,
            "local": self.local, "remote": self.remote, "base": self.base, "state": state,
            "head": head, "owner": self.owner, "pending": self.pending}),
        )
    }

    pub fn api(&self, store: &Store) -> Result<Repository> {
        ensure!(
            self.url == crate::server(),
            "FLOW_URL differs from the linked server. Use the original address or disconnect."
        );
        ensure!(
            self.local_workspace == store.state.active,
            "Switch to the connected workspace '{}' first.",
            self.local_workspace
        );
        let head = &store.state.workspaces[&self.local_workspace].head;
        ensure!(
            reconcile::contains(store, head, &self.local)?,
            "The connected workspace was replaced. Disconnect and reconnect before replicating."
        );
        crate::connect(&self.repo)
    }

    pub(crate) fn previous(&self, store: &Store) -> Result<Tree> {
        if self.seed {
            Ok(Tree::new())
        } else {
            Ok(store.revision(&self.local)?.tree)
        }
    }

    fn verify(&self, ws: &Workspace) -> Result<()> {
        ensure!(
            ws.name == self.workspace
                && ws.owner == self.owner
                && ws.base == self.base
                && ws.branch == self.branch
                && ws.paths == self.paths,
            "The server workspace was replaced. Preserve this checkout and open a new one."
        );
        Ok(())
    }

    fn key(&self, operation: &str, id: &str) -> String {
        let payload = format!("{}:{}:{id}", self.nonce, self.remote);
        format!("{operation}-{}", blake3::hash(payload.as_bytes()).to_hex())
    }
}

pub fn unlink(cli: &Cli, store: &Store) -> Result<()> {
    let dir = store.root.join(".flow");
    fs::remove_file(dir.join(FILE)).context("No hybrid link to remove.")?;
    fs::File::open(dir)?.sync_all()?;
    cli.print(
        json!({"connected": false}),
        "Disconnected. Local history and server checkpoints are intact.",
    )
}

// Restrict sparse reads on both sides of the wire. Never let an untrusted
// manifest supply paths, modes or content IDs to the filesystem unchecked.
fn snapshot(api: &Repository, head: &str, paths: &[String]) -> Result<Tree> {
    let mut entries = if paths.is_empty() {
        api.tree(head, None)?
    } else {
        Default::default()
    };
    for prefix in paths {
        entries.extend(api.tree(head, Some(prefix))?);
    }
    let mut tree = Tree::new();
    for (path, value) in entries {
        ensure!(
            working::selected(&path, paths),
            "Server returned an unselected path {path}."
        );
        tree.insert(path, Entry::decode(&value).map_err(anyhow::Error::msg)?);
    }
    flow_local::validate_tree(&tree)?;
    Ok(tree)
}

fn fetch(store: &Store, api: &Repository, hash: &str) -> Result<()> {
    flow_local::validate_hash(hash)?;
    let bytes = api.blob(hash)?;
    ensure!(
        blake3::hash(&bytes).to_hex().as_str() == hash,
        "Server sent corrupt file contents."
    );
    store.put_blob(&bytes)?;
    Ok(())
}

fn hydrate(store: &Store, api: &Repository, old: &Tree, new: &Tree) -> Result<()> {
    let mut known: HashSet<_> = old.values().map(|e| &e.hash).collect();
    for entry in new.values() {
        if known.insert(&entry.hash) {
            fetch(store, api, &entry.hash)?;
        }
    }
    working::check_snapshot(store, new)
}

fn attach(store: &mut Store, cfg: Config<'_>, create: bool) -> Result<Link> {
    ensure!(
        load(store)?.is_none() && crate::shared::description(store)?.is_none(),
        "Already connected. Run 'flow disconnect' before changing servers."
    );
    validate_name(cfg.workspace).map_err(anyhow::Error::msg)?;
    validate_name(cfg.branch).map_err(anyhow::Error::msg)?;
    for p in cfg.paths {
        validate_path(p).map_err(anyhow::Error::msg)?;
    }
    ensure!(
        !create || (!cfg.resume && cfg.branch == "main"),
        "New server repositories start on main."
    );
    let local_workspace = store.state.active.clone();
    let mut local = store.state.workspaces[&local_workspace].head.clone();
    let tree = store.revision(&local)?.tree;
    offline::require_clean(store, &tree)?;
    let api = crate::connect(cfg.repo)?;
    let (ws, current) = if cfg.resume {
        let ws = api.writable_workspace(cfg.workspace)?;
        ensure!(
            ws.branch == cfg.branch,
            "Use --branch {} to resume this workspace.",
            ws.branch
        );
        ensure!(cfg.paths.is_empty() || cfg.paths == ws.paths,
            "Sparse paths differ from the server workspace. Omit --sparse to use the original paths.");
        for p in &ws.paths {
            validate_path(p).map_err(anyhow::Error::msg)?;
        }
        let current = snapshot(&api, &ws.head, &ws.paths)?;
        (ws, current)
    } else {
        // Compare before reserving a name when connecting existing history.
        let target = if create {
            api.init()?.head
        } else {
            crate::branch_head(&api, cfg.branch)?
        };
        let current = snapshot(&api, &target, cfg.paths)?;
        ensure!(tree.is_empty() || current.is_empty() || tree == current,
            "These repositories have different snapshots. Open the server project in a new directory.");
        ensure!(
            tree.keys().all(|p| working::selected(p, cfg.paths)),
            "Local history includes paths outside the sparse selection. Open a new checkout."
        );
        let ws = api.create_workspace(&CreateWorkspace {
            name: cfg.workspace.into(),
            branch: cfg.branch.into(),
            at: Some(target.clone()),
            paths: cfg.paths.to_owned(),
        })?;
        ensure!(
            ws.head == target
                && ws.base == target
                && ws.paths == cfg.paths
                && ws.branch == cfg.branch,
            "Unexpected initial workspace state."
        );
        (ws, current)
    };
    ensure!(ws.name == cfg.workspace, "Unexpected server workspace.");
    ensure!(
        tree.is_empty() || tree == current || (!cfg.resume && current.is_empty()),
        "Local history differs from this checkpoint. Resume into an empty checkout."
    );
    let seed = !tree.is_empty() && current.is_empty();
    let mut task = cfg.task.to_owned();
    if cfg.resume && !cfg.task_provided && ws.head != ws.base {
        if let Some(checkpoint) = api.show(&ws.head)?.checkpoint.filter(|c| {
            c.revision == ws.head
                && c.workspace == ws.name
                && c.repo == cfg.repo
                && c.base == ws.base
                && c.author == ws.owner
        }) {
            ensure!(
                !checkpoint.task.trim().is_empty()
                    && checkpoint.task.len() <= 256
                    && !checkpoint.task.contains(char::is_control),
                "Invalid server checkpoint task."
            );
            task = checkpoint.task;
        }
    }
    let integrated = if cfg.resume {
        let target = crate::branch_head(&api, &ws.branch)?;
        crate::local::common_base(&api, &ws.head, &target)?.as_ref() == Some(&ws.head)
    } else {
        true
    };
    if tree.is_empty() && !current.is_empty() {
        hydrate(store, &api, &tree, &current)?;
        let message = format!("Open {}/{} at {}", cfg.repo, ws.name, ws.head);
        local = reconcile::record(store, vec![local], current, &message)?;
        working::transition(store, &tree, &local, working::Publication::Operation)?;
        store
            .state
            .workspaces
            .get_mut(&local_workspace)
            .unwrap()
            .head = local.clone();
        store.persist(&message)?;
        working::resume(store)?;
    }
    let link = Link {
        url: crate::server(),
        repo: cfg.repo.into(),
        branch: ws.branch,
        workspace: ws.name,
        local_workspace,
        task,
        paths: ws.paths,
        local,
        remote: ws.head,
        base: ws.base,
        owner: ws.owner,
        nonce: uuid::Uuid::new_v4().simple().to_string(),
        integrated,
        seed,
        pending: None,
        review_target: None,
        publication: None,
    };
    offline::cache(store, FILE, &link)?;
    Ok(link)
}

pub fn open(cli: &Cli, dir: &Path, cfg: Config<'_>) -> Result<()> {
    let outside_metadata = |path: &Path| {
        !path
            .components()
            .filter_map(|p| p.as_os_str().to_str())
            .any(|p| p.eq_ignore_ascii_case(".flow") || p.eq_ignore_ascii_case(".git"))
    };
    ensure!(
        outside_metadata(dir),
        "Choose a directory outside repository metadata."
    );
    let parent = dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    crate::check_new_checkout_parent(dir)?;
    fs::create_dir_all(parent)?;
    let exists = dir.try_exists()?;
    let staging_parent = if exists { dir } else { parent };
    ensure!(
        !dir.is_symlink()
            && (!exists || fs::read_dir(dir)?.next().is_none())
            && outside_metadata(&staging_parent.canonicalize()?),
        "Choose a new or empty checkout directory."
    );
    if exists {
        flow_local::require_case_sensitive(dir)?;
    }
    // A failed transfer leaves the destination untouched. A server workspace
    // created just before a disconnect remains recoverable using --resume.
    let stage = tempfile::Builder::new()
        .prefix(".flow-open-")
        .tempdir_in(staging_parent)?;
    let store_dir = stage.path().join("checkout");
    fs::create_dir(&store_dir)?;
    let mut store = Store::init(&store_dir)?;
    let link = attach(&mut store, cfg, false)?;
    let data = link.status(&store)?;
    drop(store);
    if exists {
        // Preserve an existing empty directory (including its permissions
        // and the caller's cwd when opening "."). Install only verified files.
        ensure!(
            !dir.is_symlink() && dir.join(".flow").symlink_metadata().is_err(),
            "Destination changed during open."
        );
        fs::rename(store_dir.join(".flow"), dir.join(".flow"))?;
        stage.close()?;
        let destination = Store::open(dir)?;
        working::checkout(
            &destination,
            &Tree::new(),
            &destination.revision(&link.local)?.tree,
        )?;
    } else {
        fs::rename(&store_dir, dir)
            .context("Cannot publish checkout. Use --resume in a new directory.")?;
    }
    fs::File::open(staging_parent)?.sync_all()?;
    cli.print(
        data,
        format!(
            "Opened {}/{} in {}. Saves stay local until checkpointed.",
            link.repo,
            link.workspace,
            dir.display()
        ),
    )
}

pub fn link(cli: &Cli, store: &mut Store, cfg: Config<'_>, create: bool) -> Result<()> {
    let link = attach(store, cfg, create)?;
    cli.print(
        link.status(store)?,
        format!(
            "Linked {} to {}/{}. Use 'flow checkpoint' to share saved changes.",
            link.local_workspace, link.repo, link.workspace
        ),
    )
}

// Background replication takes short local locks for metadata and individual
// immutable blob reads. It never holds a checkout lock during network I/O.
enum Access<'a> {
    Held(&'a Store),
    Background(&'a Path),
}

impl Access<'_> {
    fn read<T>(&self, f: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        match self {
            Access::Held(store) => f(store),
            Access::Background(dir) => f(&Store::open(dir)?),
        }
    }

    fn checked<T>(
        &self,
        expected: &Link,
        head: &str,
        f: impl FnOnce(&Store) -> Result<T>,
    ) -> Result<T> {
        self.read(|store| {
            ensure!(
                load(store)?.as_ref() == Some(expected)
                    && store.state.active == expected.local_workspace
                    && reconcile::contains(
                        store,
                        &store.state.workspaces[&expected.local_workspace].head,
                        head
                    )?,
                "The linked workspace changed during replication. Retry checkpoint."
            );
            f(store)
        })
    }
}

fn plan(store: &Store, link: &Link, head: &str) -> Result<(Save, Vec<String>)> {
    let old = link.previous(store)?;
    let revision = store.revision(head)?;
    working::check_snapshot(store, &revision.tree)?;
    let mut known: HashSet<_> = old.values().map(|e| &e.hash).collect();
    let mut blobs = Vec::new();
    let mut changes = Patch::new();
    for path in reconcile::changed(&old, &revision.tree) {
        ensure!(
            working::selected(path, &link.paths),
            "{path} is outside the server workspace paths."
        );
        let entry = revision.tree.get(path);
        if let Some(e) = entry {
            if known.insert(&e.hash) {
                blobs.push(e.hash.clone());
            }
        }
        changes.insert(path.to_owned(), entry.map(Entry::encode));
    }
    let message = revision.message;
    let message = if message.trim().is_empty() || message.len() > 16384 || message.contains('\0') {
        format!("Checkpoint {head}")
    } else {
        message
    };
    Ok((
        Save {
            workspace: link.workspace.clone(),
            checkpoint: Some(flow_core::CheckpointRequest {
                local_id: head.to_owned(),
                task: link.task.clone(),
            }),
            expected_head: link.remote.clone(),
            changes,
            message,
            key: link.key("save", head),
        },
        blobs,
    ))
}

fn replicate(access: Access<'_>, expected: Option<&Link>) -> Result<Link> {
    let (mut link, api, saved) = access.read(|store| {
        let link = load(store)?.context("Connect a hybrid workspace first.")?;
        ensure!(
            expected.is_none_or(|e| e.same_checkout(&link)),
            "The hybrid link was replaced."
        );
        let api = link.api(store)?;
        let head = store.state.workspaces[&link.local_workspace].head.clone();
        if let Some(id) = &link.pending {
            ensure!(
                reconcile::contains(store, &head, id)?
                    && reconcile::contains(store, id, &link.local)?,
                "Pending checkpoint is no longer in this workspace's history."
            );
        }
        Ok((link, api, head))
    })?;
    let ws = api.writable_workspace(&link.workspace)?;
    link.verify(&ws)?;
    let moved = "Server workspace head changed. Run 'flow sync --server' before checkpointing.";
    ensure!(link.pending.is_some() || link.remote == ws.head, moved);
    // Replay a possibly committed request first. Only then can a newer local
    // revision safely use its server ID as expected_head.
    for head in link.pending.clone().into_iter().chain([saved]) {
        if !link.seed && link.local == head {
            continue;
        }
        let (request, blobs) = access.checked(&link, &head, |store| plan(store, &link, &head))?;
        let recovering = link.pending.is_some() && link.remote != ws.head;
        let mut next = link.clone();
        if !request.changes.is_empty() {
            for hash in blobs {
                let bytes = access.checked(&link, &head, |store| store.blob(&hash))?;
                ensure!(api.upload(bytes)?.hash == hash, "Server blob mismatch.");
            }
            next.pending = Some(head.clone());
            access.checked(&link, &head, |store| offline::cache(store, FILE, &next))?;
            let response = api.save(&request);
            // A definite refusal of a fresh request cannot have committed.
            // For transport failures leave pending intact for receipt replay.
            if let Err(error) = &response {
                if link.pending.is_none()
                    && error
                        .downcast_ref::<ApiError>()
                        .is_some_and(|e| matches!(e.status, 400 | 403 | 409 | 422))
                {
                    access.checked(&next, &head, |store| offline::cache(store, FILE, &link))?;
                }
            }
            link = next.clone();
            next.remote = response?.id;
            next.integrated = false;
            next.review_target = None;
        }
        next.local = head.clone();
        next.pending = None;
        next.seed = false;
        access.checked(&link, &head, |store| offline::cache(store, FILE, &next))?;
        // A peer may have checkpointed again since the lost acknowledgement.
        // Keep the recovered pair, but require a sync before sending more.
        ensure!(!recovering || next.remote == ws.head, moved);
        link = next;
    }
    Ok(link)
}

pub fn checkpoint(store: &Store) -> Result<Link> {
    replicate(Access::Held(store), None)
}

pub fn background(dir: &Path, expected: &Link) -> Result<Link> {
    replicate(Access::Background(dir), Some(expected))
}

// Retain conflict sides for offline inspection, including the branch bytes
// that have never been present in this checkout.
fn remember<T>(store: &Store, api: &Repository, result: Result<T>) -> Result<T> {
    let Some(error) = result
        .as_ref()
        .err()
        .and_then(|e| e.downcast_ref::<ApiError>())
        .filter(|e| !e.detail.conflicts.is_empty())
    else {
        return result;
    };
    let sparse = working::sparse(store)?;
    let mut known = HashSet::new();
    let list = &error.detail.conflicts;
    for c in list.iter().filter(|c| working::selected(&c.path, &sparse)) {
        for hash in [&c.base, &c.ours, &c.theirs].into_iter().flatten() {
            if known.insert(hash) && store.blob(hash).is_err() {
                fetch(store, api, hash)?;
            }
        }
    }
    offline::cache(store, "conflicts.json", &(store.head(), list))?;
    result
}

fn acknowledge(store: &Store, link: &Link) -> Result<()> {
    offline::cache(store, FILE, link)?;
    let conflicts = store.root.join(".flow/conflicts.json");
    if conflicts.try_exists()? {
        fs::remove_file(conflicts)?;
    }
    Ok(())
}

fn submit(cli: &Cli, store: &Store) -> Result<()> {
    let mut link = checkpoint(store)?;
    let api = link.api(store)?;
    let publish = |link: &Link| {
        remember(
            store,
            &api,
            api.submit(&Submit {
                workspace: link.workspace.clone(),
                expected_head: link.remote.clone(),
                target: link.branch.clone(),
                expected_target: None,
                key: link.key("submit", link.review_target.as_deref().unwrap_or_default()),
            }),
        )
    };
    let mut outcome = publish(&link)?;
    if outcome.status == "pending_review" {
        let current = crate::branch_head(&api, &link.branch)?;
        if current != outcome.head {
            // The original receipt is still valid but its review has gone
            // stale (or was approved). Start one new submission for this tip.
            link.review_target = Some(current);
            offline::cache(store, FILE, &link)?;
            outcome = publish(&link)?;
        }
    }
    link.integrated = outcome.status == "integrated";
    acknowledge(store, &link)?;
    cli.outcome(&outcome, &outcome.head)
}

fn sync(cli: &Cli, store: &mut Store, mut link: Link, ours: Tree) -> Result<()> {
    let api = link.api(store)?;
    let ws = api.writable_workspace(&link.workspace)?;
    link.verify(&ws)?;
    if ws.head != link.remote {
        // A lost acknowledgement and a second machine's checkpoint are not
        // the same merge base. With an already-advanced expected_head this
        // request can only return the receipt or fail the stale-head guard.
        if let Some(id) = link.pending.clone() {
            let (request, _) = plan(store, &link, &id)?;
            match api.save(&request) {
                Ok(receipt) => {
                    link.local = id;
                    link.remote = receipt.id;
                    link.seed = false;
                    link.integrated = false;
                    link.review_target = None;
                }
                Err(e)
                    if e.downcast_ref::<ApiError>()
                        .is_some_and(|e| e.detail.code == "stale_head") => {}
                Err(e) => return Err(e),
            }
            link.pending = None;
        }
        ensure!(
            link.remote == ws.head || api.merge_base(&link.remote, &ws.head)?.id == link.remote,
            "Server workspace history was replaced. Open a new checkout instead."
        );
        offline::cache(store, FILE, &link)?;
    }
    let target = crate::branch_head(&api, &link.branch)?;
    let remote = remember(
        store,
        &api,
        api.sync(
            &ws.name,
            &SyncRequest {
                expected_head: ws.head.clone(),
                at: target.clone(),
                key: link.key("sync", &format!("{}:{target}", ws.head)),
            },
        ),
    )?;
    link.verify(&remote)?;
    let mut head = store.state.workspaces[&link.local_workspace].head.clone();
    if remote.head != link.remote {
        let mut before = link.clone();
        let incoming = snapshot(&api, &remote.head, &link.paths)?;
        hydrate(store, &api, &ours, &incoming)?;
        let previous = link.previous(store)?;
        let (merged, conflicts) = reconcile::merge_trees(store, &previous, &ours, &incoming)?;
        if !conflicts.is_empty() {
            return Err(offline::report_conflict(store, conflicts)?);
        }
        let message = format!("Sync {}/{} at {}", link.repo, link.workspace, remote.head);
        if merged == incoming {
            if merged != ours {
                head = reconcile::record(store, vec![head], merged, &message)?;
            }
            link.local = head.clone();
            link.seed = false;
        } else if incoming != previous {
            // Keep the exact incoming tree as a second parent. A later
            // checkpoint must publish all still-unreplicated local edits.
            link.local = reconcile::record(store, vec![link.local], incoming, &message)?;
            head = reconcile::record(store, vec![head, link.local.clone()], merged, &message)?;
            link.seed = false;
        }
        if head != store.state.workspaces[&link.local_workspace].head {
            if store.revision(&head)?.tree != ours {
                working::transition(store, &ours, &head, working::Publication::Operation)?;
            }
            before.publication = Some(Publication {
                head: head.clone(),
                local: link.local.clone(),
                remote: remote.head.clone(),
                integrated: remote.head == target,
            });
            offline::cache(store, FILE, &before)?;
            store
                .state
                .workspaces
                .get_mut(&link.local_workspace)
                .unwrap()
                .head = head.clone();
            store.persist(&message)?;
        }
        link.remote = remote.head;
        link.review_target = None;
    }
    link.integrated = link.remote == target;
    link.pending = None;
    acknowledge(store, &link)?;
    cli.print(
        json!({"head":head, "remote_head":link.remote, "name":link.workspace,
        "replication":link.status(store)?}),
        format!(
            "Synced {}/{} at {}.",
            link.repo, link.workspace, link.remote
        ),
    )
}

pub fn exchange(cli: &Cli, store: &mut Store, submit_changes: bool) -> Result<()> {
    let link = load(store)?.context("Connect a hybrid workspace first.")?;
    let head = &store.state.workspaces[&store.state.active].head;
    let tree = store.revision(head)?.tree;
    offline::require_clean(store, &tree)?;
    if submit_changes {
        submit(cli, store)
    } else {
        sync(cli, store, link, tree)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_sync_uses_published_head_and_keeps_unsent_edits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::init(dir.path())?;
        let old = store.state.workspaces["default"].head.clone();
        let remote = Entry {
            hash: store.put_blob(b"incoming")?,
            mode: flow_local::REGULAR,
        };
        let mut tree = Tree::from([("shared".to_owned(), remote)]);
        let incoming = reconcile::record(&store, vec![old.clone()], tree.clone(), "sync")?;
        let mine = Entry {
            hash: store.put_blob(b"local")?,
            mode: flow_local::EXECUTABLE,
        };
        tree.insert("mine".into(), mine.clone());
        let merged = reconcile::record(&store, vec![old.clone(), incoming.clone()], tree, "merge")?;
        let link: Link = serde_json::from_value(json!({
            "url":"https://flow.example", "repo":"repo", "branch":"main", "workspace":"worker",
            "local_workspace":"default", "owner":"bot", "task":"test", "paths":[],
            "local":old, "remote":"before", "base":"before", "nonce":"checkout",
            "seed":false, "integrated":true,
            "publication":{"head":merged,"local":incoming,"remote":"after","integrated":true}
        }))?;
        offline::cache(&store, FILE, &link)?;
        assert_eq!(load(&store)?.unwrap().remote, "before");
        store.state.workspaces.get_mut("default").unwrap().head = merged.clone();
        store.persist("merge")?;
        drop(store);

        let store = Store::open(dir.path())?;
        let mut recovered = load(&store)?.unwrap();
        assert_eq!(recovered.remote, "after");
        assert_eq!(recovered.status(&store)?["state"], "saved");
        let (request, blobs) = plan(&store, &recovered, &merged)?;
        assert_eq!(request.expected_head, "after");
        assert_eq!(
            request.changes,
            Patch::from([("mine".into(), Some(mine.encode()))])
        );
        assert_eq!(blobs, vec![mine.hash]);
        recovered.paths = vec!["shared".into()];
        assert!(plan(&store, &recovered, &merged).is_err());
        recovered.paths = vec!["mine".into()];
        assert!(plan(&store, &recovered, &old).is_err());
        Ok(())
    }
}
