//! Explicit snapshot exchange. A link is a local preference, never part of
//! imported or backed-up history. A normal offline command never follows it.
use crate::{offline, reconcile, working, Cli};
use anyhow::{ensure, Context, Result};
use flow_client::Repository;
use flow_core::{validate_name, CreateWorkspace, Outcome, Patch, Save, Submit};
use flow_local::{Entry, Store, Tree, REGULAR};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::HashSet, fs};

const FILE: &str = "connection.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Link {
    url: String,
    repo: String,
    branch: String,
    workspace: String,
    local: String,
    remote: Option<String>,
    nonce: String,
}

pub fn description(store: &Store) -> Result<Option<String>> {
    let link: Option<Link> = offline::cached(store, FILE)?;
    Ok(link.map(|l| format!("{} → {}/{}", l.workspace, l.repo, l.branch)))
}

fn regular(tree: &Tree) -> Result<()> {
    if let Some((path, _)) = tree.iter().find(|(_, v)| v.mode != REGULAR) {
        anyhow::bail!("The shared server cannot preserve executable modes or symlinks ({path}). Keep this project local or use Git export.");
    }
    Ok(())
}

// Interpret only validated repository-relative paths, never server-provided
// filesystem paths. The content endpoint is verified independently below.
fn snapshot(api: &Repository, id: &str) -> Result<Tree> {
    let tree: Tree = api
        .tree(id, None)?
        .into_iter()
        .map(|(p, hash)| {
            (
                p,
                Entry {
                    hash,
                    mode: REGULAR,
                },
            )
        })
        .collect();
    flow_local::validate_tree(&tree)?;
    Ok(tree)
}

pub fn link(cli: &Cli, store: &Store, repo: &str, branch: &str, create: bool) -> Result<()> {
    ensure!(
        !store.root.join(".flow").join(FILE).try_exists()?,
        "Already connected. Run 'flow disconnect' before changing servers."
    );
    validate_name(branch).map_err(anyhow::Error::msg)?;
    ensure!(
        !create || branch == "main",
        "New server repositories start on main."
    );
    let active = &store.state.active;
    let head = &store.state.workspaces[active].head;
    let tree = store.revision(head)?.tree;
    regular(&tree)?;
    offline::require_clean(store, &tree)?;
    let api = crate::connect(repo)?;
    let remote = if create {
        api.init()?.head
    } else {
        crate::branch_head(&api, branch)?
    };
    let current = snapshot(&api, &remote)?;
    ensure!(tree.is_empty()||current.is_empty()||tree==current,
        "These repositories have different nonempty snapshots. Use an empty repository or start with matching files.");
    let pull = tree.is_empty() && !current.is_empty();
    let link = Link {
        repo: repo.to_owned(),
        url: crate::server(),
        branch: branch.to_owned(),
        workspace: active.clone(),
        local: head.clone(),
        remote: (!pull).then_some(remote),
        nonce: uuid::Uuid::new_v4().simple().to_string(),
    };
    offline::cache(store, FILE, &link)?;
    let next = if pull {
        "Run 'flow sync --server' to fetch the shared files first."
    } else {
        "Use 'flow submit --server' to share the saved snapshot."
    };
    cli.print(
        json!({"repo":repo,"branch":branch,"workspace":active,"needs_sync":pull}),
        format!("Linked {active} to {repo}/{branch}. {next}"),
    )
}

pub fn unlink(cli: &Cli, store: &Store) -> Result<()> {
    fs::remove_file(store.root.join(".flow").join(FILE)).context("No server link to remove.")?;
    cli.print(
        json!({"connected":false}),
        "Disconnected. All saved history is intact.",
    )
}

pub fn exchange(cli: &Cli, store: &mut Store, submit: bool) -> Result<()> {
    let mut link: Link = offline::cached(store, FILE)?.context("Run 'flow connect REPO' first.")?;
    ensure!(
        link.url == crate::server(),
        "FLOW_URL differs from the linked server. Use the original address or disconnect."
    );
    ensure!(
        store.state.active == link.workspace,
        "Switch to the connected workspace '{}' first.",
        link.workspace
    );
    let head = store.state.workspaces[&link.workspace].head.clone();
    ensure!(
        reconcile::contains(store, &head, &link.local)?,
        "The connected workspace was replaced. Run 'flow disconnect' before reconnecting."
    );
    let tree = store.revision(&head)?.tree;
    regular(&tree)?;
    offline::require_clean(store, &tree)?;
    let api = crate::connect(&link.repo)?;
    let target = crate::branch_head(&api, &link.branch)?;
    let current = snapshot(&api, &target)?;
    if submit {
        ensure!(
            link.remote.as_ref() == Some(&target) || tree == current,
            "Server head changed. Run 'flow sync --server' before publishing."
        );
        let outcome = publish(store, &link, &api, &head, &target, &current, &tree)?;
        if outcome.status == "integrated" {
            link.local = head;
            link.remote = Some(outcome.head.clone());
            offline::cache(store, FILE, &link)?;
        }
        return cli.outcome(&outcome, &outcome.head);
    }
    let base = match &link.remote {
        Some(id) if id == &target => current.clone(),
        Some(id) => snapshot(&api, id)?,
        None => Tree::new(),
    };
    let mut known: HashSet<_> = tree.values().map(|e| &e.hash).collect();
    for entry in current.values().chain(base.values()) {
        if known.insert(&entry.hash) {
            let data = api.blob(&entry.hash)?;
            ensure!(
                blake3::hash(&data).to_hex().as_str() == entry.hash,
                "Server sent corrupt file contents."
            );
            store.put_blob(&data)?;
        }
    }
    let (merged, conflicts) = reconcile::merge_trees(store, &base, &tree, &current)?;
    if !conflicts.is_empty() {
        return Err(offline::report_conflict(store, conflicts)?);
    }
    if merged != tree {
        let message = format!("Sync {}/{} at {target}", link.repo, link.branch);
        let new = reconcile::record(store, vec![head], merged.clone(), &message)?;
        working::transition(store, &tree, &new, working::Publication::Operation)?;
        store
            .state
            .workspaces
            .get_mut(&link.workspace)
            .unwrap()
            .head = new;
        store.persist(&message)?;
    }
    link.remote = Some(target.clone());
    link.local = store.state.workspaces[&link.workspace].head.clone();
    offline::cache(store, FILE, &link)?;
    cli.print(
        json!({"head":link.local,"remote_head":target,"name":link.workspace}),
        format!("Synced server snapshot {target} into {}.", link.workspace),
    )
}

// A retry after a lost response recreates the exact requests. New snapshots
// have different keys. The server checks the exact target head under lock.
fn publish(
    store: &Store,
    link: &Link,
    api: &Repository,
    local: &str,
    target: &str,
    current: &Tree,
    tree: &Tree,
) -> Result<Outcome> {
    if current == tree {
        return Ok(Outcome {
            status: "integrated".into(),
            head: target.into(),
            candidate: target.into(),
        });
    }
    let key = blake3::hash(format!("{}:{local}:{target}", link.nonce).as_bytes())
        .to_hex()
        .to_string();
    let name = format!("local-{}", &key[..40]);
    let request = CreateWorkspace {
        name: name.clone(),
        branch: link.branch.clone(),
        at: Some(target.into()),
        paths: vec![],
    };
    if let Err(e) = api.create_workspace(&request) {
        if !e
            .downcast_ref::<flow_client::ApiError>()
            .is_some_and(|err| err.detail.code == "already_exists")
        {
            return Err(e);
        }
        let ws = api.workspace(&name)?;
        ensure!(
            ws.base == target && ws.branch == link.branch && ws.paths.is_empty(),
            "Unexpected server workspace for retry."
        );
    }
    let mut known: HashSet<_> = current.values().map(|e| &e.hash).collect();
    let mut changes = Patch::new();
    for path in reconcile::changed(current, tree) {
        let hash = tree.get(path).map(|e| &e.hash);
        if let Some(id) = hash {
            if known.insert(id) {
                ensure!(
                    api.upload(store.blob(id)?)?.hash == *id,
                    "Server blob mismatch at {path}"
                );
            }
        }
        changes.insert(path.into(), hash.cloned());
    }
    let saved = api.save(&Save {
        workspace: name.clone(),
        expected_head: target.into(),
        changes,
        message: format!("Publish local snapshot {local}"),
        key: format!("save-{key}"),
    })?;
    api.submit(&Submit {
        workspace: name,
        expected_head: saved.id,
        target: link.branch.clone(),
        expected_target: Some(target.into()),
        key: format!("submit-{key}"),
    })
}
