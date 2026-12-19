//! Single-writer, offline CLI. Commits, refs and operation history are owned
//! by flow-local. Working files are never the only copy of a saved revision.
use crate::{
    hybrid, monitor, monitored,
    reconcile::{self, changed, ResultHead},
    working, Cli, Command, FileOutput, WorkspaceCommand,
};
use anyhow::{bail, ensure, Context, Result};
use flow_core::{validate_name, validate_path, Conflict};
use flow_local::{Revision, Store, Tree, Workspace};
use serde_json::{json, Value};
use std::{
    collections::{HashSet, VecDeque},
    env, fs,
    io::Write,
    path::PathBuf,
};
use working::Publication;

pub fn find() -> Result<Option<PathBuf>> {
    let cwd = env::current_dir()?;
    for dir in cwd.ancestors() {
        let meta = dir.join(".flow");
        ensure!(!meta.is_symlink(), "Refusing linked .flow metadata.");
        if meta.try_exists()? {
            // A damaged local repository must never be interpreted as a
            // server checkout and cause an unexpected outbound request.
            if Store::is_local(dir) || !meta.join("state.json").is_file() {
                return Ok(Some(dir.to_owned()));
            }
            break;
        }
    }
    Ok(None)
}

pub fn init(cli: &Cli) -> Result<()> {
    let root = env::current_dir()?;
    ensure!(
        !root
            .ancestors()
            .any(|dir| dir.join(".flow").symlink_metadata().is_ok()),
        "Already inside a Flow checkout. Run 'flow status' or choose another directory."
    );
    let store = Store::init(&root)?;
    auto_backup(cli, Ok(&store));
    cli.print(json!({"mode":"local","head":store.state.workspaces["default"].head,"branch":"main","root":root}),
        format!("Initialized local Flow repository in {}. Review 'flow status' before saving.", root.display()))
}

fn resolve(store: &Store, spec: &str) -> Result<String> {
    if spec == "HEAD" {
        return Ok(store.state.workspaces[&store.state.active].head.clone());
    }
    if flow_local::validate_hash(spec).is_ok() {
        return Ok(spec.to_owned());
    }
    if let Some(id) = store.state.branches.get(spec) {
        return Ok(id.clone());
    }
    bail!("Unknown branch or revision. Use 'flow history' for the complete ID.")
}

pub(crate) fn cache<T: serde::Serialize>(store: &Store, name: &str, data: &T) -> Result<()> {
    let dir = store.root.join(".flow");
    let mut tmp = store.temporary()?;
    tmp.write_all(&serde_json::to_vec(data)?)?;
    tmp.as_file().sync_all()?;
    tmp.persist(dir.join(name))?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

pub(crate) fn cached<T: serde::de::DeserializeOwned>(
    store: &Store,
    name: &str,
) -> Result<Option<T>> {
    let path = store.root.join(".flow").join(name);
    ensure!(!path.is_symlink(), "Unexpected link at .flow/{name}");
    if !path.try_exists()? {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&fs::read(path)?)?))
}

enum Scan {
    Inspect,
    Verify,
    Save,
    VerifiedSave,
}

// Explicitly restored files stay visible even if a later ignore rule would
// hide them. This hint never supplies content, only previously tracked names.
fn restored(store: &Store) -> Result<Option<String>> {
    Ok(cached::<(String, String, String)>(store, "restored.json")?
        .filter(|(name, head, _)| {
            name == &store.state.active && head == &store.state.workspaces[name].head
        })
        .map(|(_, _, rev)| rev))
}

fn scan(store: &Store, old: &Tree, mode: Scan) -> Result<Tree> {
    let collect = |tracked: &Tree| match mode {
        Scan::Inspect => working::inspect(store, tracked),
        Scan::Verify => working::scan(store, tracked, false),
        Scan::Save => working::scan(store, tracked, true),
        Scan::VerifiedSave => working::verified_save(store, tracked),
    };
    if let Some(rev) = restored(store)? {
        let mut tracked = store.revision(&rev)?.tree;
        tracked.extend(old.clone());
        return collect(&tracked);
    }
    collect(old)
}

pub(crate) fn require_clean(store: &Store, old: &Tree) -> Result<()> {
    if let Some(p) = changed(old, &scan(store, old, Scan::Verify)?).first() {
        // Invalidate both hints in case a mapped write changed no stat fields.
        working::discard_index(store);
        let _ = monitor::begin(store);
        bail!("Local edits at {p}. Check 'flow status --verify', then run 'flow save --verify MESSAGE' or move the edits before continuing.");
    }
    // The user may have manually reverted the entire restore. Do not let an
    // old hint accidentally track ignored build output on a subsequent visit.
    let hint = store.root.join(".flow/restored.json");
    if hint.try_exists()? {
        fs::remove_file(hint)?;
    }
    Ok(())
}

fn ws_value(name: &str, ws: &Workspace) -> Value {
    json!({"name":name,"branch":ws.branch,"head":ws.head})
}

fn metadata(id: &str, rev: &Revision) -> Value {
    json!({"id":id,"author":rev.author,"message":rev.message,"parents":rev.parents,"timestamp":rev.timestamp})
}

fn parent_tree(store: &Store, rev: &Revision) -> Result<Tree> {
    Ok(match rev.parents.first() {
        Some(parent) => store.revision(parent)?.tree,
        None => Tree::new(),
    })
}

fn history(cli: &Cli, store: &Store, head: &str, limit: usize, path: Option<&str>) -> Result<()> {
    ensure!(
        (1..=10_000).contains(&limit),
        "Use a history limit from 1 to 10000."
    );
    if let Some(p) = path {
        validate_path(p).map_err(anyhow::Error::msg)?;
    }
    let mut todo = VecDeque::from([head.to_owned()]);
    let mut seen = HashSet::new();
    let mut records = Vec::new();
    let mut lines = Vec::new();
    while let Some(id) = todo.pop_front() {
        if !seen.insert(id.clone()) {
            continue;
        }
        let rev = if path.is_some() {
            store.revision(&id)?
        } else {
            store.summary(&id)?
        };
        todo.extend(rev.parents.iter().cloned());
        if let Some(p) = path {
            if rev.tree.get(p) == parent_tree(store, &rev)?.get(p) {
                continue;
            }
        }
        lines.push(format!(
            "{id}  {}  {}  {}",
            rev.timestamp, rev.author, rev.message
        ));
        records.push(metadata(&id, &rev));
        if records.len() == limit {
            break;
        }
    }
    cli.print(records, lines.join("\n"))
}

fn show_file(
    cli: &Cli,
    store: &Store,
    path: &str,
    hash: &str,
    revision: Option<&str>,
    side: Option<&str>,
) -> Result<()> {
    let bytes = store.blob(hash)?;
    if cli.json {
        cli.print(
            FileOutput {
                path,
                hash: Some(hash),
                revision,
                side,
                bytes: &bytes,
            },
            "",
        )
    } else {
        crate::write_stdout(|out| out.write_all(&bytes))
    }
}

fn kind(before: Option<&flow_local::Entry>, after: Option<&flow_local::Entry>) -> &'static str {
    if before.is_none() {
        "added"
    } else if after.is_none() {
        "deleted"
    } else {
        "modified"
    }
}

// A restored snapshot can opt ignored names back in, so it must use the
// complete scanner. Verification before checkout never calls this helper.
fn delta(
    store: &Store,
    old: &Tree,
    ticket: Option<&monitor::Ticket>,
    save: bool,
) -> Result<Option<monitored::Changes>> {
    let Some(paths) = ticket.and_then(|t| t.paths.as_deref()) else {
        return Ok(None);
    };
    if restored(store)?.is_some() {
        return Ok(None);
    }
    monitored::changes(store, old, paths, save)
}

pub(crate) fn inspect(store: &Store, old: &Tree, verify: bool) -> Result<monitored::Changes> {
    let ticket = monitor::begin(store);
    let candidates = ticket.as_ref().filter(|_| !verify);
    let (changes, fast) = if let Some(changes) = delta(store, old, candidates, false)? {
        (changes, true)
    } else {
        let files = scan(
            store,
            old,
            if verify { Scan::Verify } else { Scan::Inspect },
        )?;
        if verify {
            working::discard_index(store);
        }
        let changes = changed(old, &files)
            .into_iter()
            .map(|path| (path.to_owned(), files.get(path).cloned()))
            .collect();
        (changes, false)
    };
    if let Some(ticket) = ticket {
        ticket.finish(
            store,
            fast,
            changes.iter().map(|change| change.0.clone()).collect(),
        );
    }
    Ok(changes)
}

#[cfg(target_os = "linux")]
pub(crate) fn warm_monitor(store: &Store) -> Result<()> {
    let current = &store.state.workspaces[&store.state.active];
    inspect(store, &store.revision(&current.head)?.tree, false)?;
    Ok(())
}

fn save(
    store: &mut Store,
    ws: &Workspace,
    active: &str,
    message: &str,
    verify: bool,
) -> Result<String> {
    let mut tree = store.revision(&ws.head)?.tree;
    let ticket = monitor::begin(store);
    let (id, fast) = store.save_transaction(&format!("Save {active}: {message}"), |store| {
        let candidates = ticket.as_ref().filter(|_| !verify);
        let fast = if let Some(changes) = delta(store, &tree, candidates, true)? {
            ensure!(
                !changes.is_empty(),
                "No local edits to save. Run 'flow status'."
            );
            for (path, entry) in changes {
                if let Some(entry) = entry {
                    tree.insert(path, entry);
                } else {
                    tree.remove(&path);
                }
            }
            true
        } else {
            let files = scan(
                store,
                &tree,
                if verify {
                    Scan::VerifiedSave
                } else {
                    Scan::Save
                },
            )?;
            ensure!(files != tree, "No local edits to save. Run 'flow status'.");
            tree = files;
            false
        };
        let id = reconcile::record(store, vec![ws.head.clone()], tree, message)?;
        store.state.workspaces.get_mut(active).unwrap().head = id.clone();
        Ok((id, fast))
    })?;
    if let Some(ticket) = ticket {
        ticket.finish(store, fast, Vec::new());
    }
    Ok(id)
}

fn diff(cli: &Cli, store: &Store, old: &Tree, verify: bool) -> Result<()> {
    let mut out = String::new();
    let mut rows = Vec::new();
    for (path, entry) in inspect(store, old, verify)? {
        let path = path.as_str();
        let before = old.get(path);
        let after = entry.as_ref();
        let left = before
            .map(|e| store.blob(&e.hash))
            .transpose()?
            .unwrap_or_default();
        let right = if after.is_some() {
            working::read(&store.root, path)?
        } else {
            Vec::new()
        };
        let patch = match (std::str::from_utf8(&left), std::str::from_utf8(&right)) {
            (Ok(a), Ok(b))
                if a.len() + b.len() <= 262144 && !a.contains('\0') && !b.contains('\0') =>
            {
                diffy::create_patch(a, b).to_string()
            }
            _ => "Binary or large file\n".into(),
        };
        let action = kind(before, after);
        out.push_str(&format!(
            "{action}  {path}  {:06o} -> {:06o}\n{patch}",
            before.map_or(0, |e| e.mode),
            after.map_or(0, |e| e.mode)
        ));
        rows.push(json!({"path":path,"kind":action,"from":before,"to":after,"patch":patch}));
    }
    if out.is_empty() {
        out.push_str("No local edits.");
    }
    cli.print(rows, out.trim_end())
}

fn conflicts(store: &Store) -> Result<Vec<Conflict>> {
    Ok(cached::<(String, Vec<Conflict>)>(store, "conflicts.json")?
        .filter(|(op, _)| op == store.head())
        .map(|(_, v)| v)
        .unwrap_or_default())
}

fn integrate(store: &Store, ours: &str, theirs: &str, submitting: bool) -> Result<String> {
    match reconcile::merge(store, ours, theirs, submitting)? {
        ResultHead::Ready(id) => Ok(id),
        ResultHead::Conflicts(list) => Err(report_conflict(store, list)?),
    }
}

pub(crate) fn report_conflict(store: &Store, list: Vec<Conflict>) -> Result<anyhow::Error> {
    cache(store, "conflicts.json", &(store.head(), &list))?;
    Ok(flow_client::ApiError {
        status: 409,
        detail: flow_core::ErrorResponse {
            code: "conflict".into(),
            message: "Incompatible edits. Both saved versions are available.".into(),
            conflicts: list,
            retryable: false,
        },
    }
    .into())
}

fn status(cli: &Cli, store: &Store, ws: &Workspace, old: &Tree, verify: bool) -> Result<()> {
    let target = &store.state.branches[&ws.branch];
    let changes = inspect(store, old, verify)?;
    let list = conflicts(store)?;
    let phase = if !list.is_empty() {
        "conflict"
    } else if reconcile::contains(store, target, &ws.head)? {
        "integrated"
    } else {
        "saved"
    };
    let name = &store.state.active;
    let mut text = format!(
        "Local workspace {name} at {}\nTarget {} at {target}\nRevision status: {phase}",
        ws.head, ws.branch
    );
    let mut edits = Vec::new();
    for (path, after) in changes {
        let change = kind(old.get(&path), after.as_ref());
        text.push_str(&format!("\n  {change}  {path}"));
        edits.push(json!({"path":path,"kind":change}));
    }
    if edits.is_empty() {
        text.push_str("\nNo local edits.");
    } else {
        text.push_str("\nUnsaved edits. Run 'flow save MESSAGE'.");
    }
    let link = hybrid::load(store)?;
    let replication = link.as_ref().map(|l| l.status(store)).transpose()?;
    let linked = link.as_ref().is_some_and(|l| &l.local_workspace == name);
    if let (Some(link), Some(info)) = (&link, &replication) {
        let state = info["state"].as_str().unwrap_or("unknown");
        text.push_str(&format!(
            "\nServer workspace {}/{} ({}) is {state}.",
            link.repo, link.workspace, link.local_workspace
        ));
        if linked && state != "integrated" && phase != "conflict" {
            text.push_str("\nUse 'flow checkpoint' for the server workspace or 'flow submit --server' for the shared branch.");
        }
    }
    if phase == "conflict" {
        text.push_str("\nRun 'flow conflicts' to inspect both versions.");
    } else if phase == "saved" && !linked {
        text.push_str("\nRun 'flow submit' to integrate your saved work.");
    } else if !linked && &ws.head != target {
        text.push_str("\nRun 'flow sync' to bring in target edits.");
    }
    let connection = crate::shared::description(store)?;
    if let Some(info) = &connection {
        text.push_str(&format!(
            "\nServer link: {info}. Use 'flow sync --server' or 'flow submit --server' explicitly."
        ));
    }
    cli.print(
        json!({"mode":"local","connection":connection,"replication":replication,"status":phase,"workspace":ws_value(name,ws),"target_head":target,
        "local_changes":edits,"conflicts":list}),
        text,
    )
}

// Backups run after publication. A full backup volume must never make a
// caller believe the save itself failed and retry the operation.
pub fn auto_backup(cli: &Cli, store: Result<&Store>) {
    if let Err(e) = store.and_then(crate::safety::auto_backup) {
        if cli.json {
            crate::diagnostic(
                json!({"code":"backup_warning","message":format!("Changes saved, automatic backup failed. {e:#}"),"retryable":false}),
            );
        } else {
            crate::diagnostic(crate::terminal_text(format_args!(
                "Flow saved the operation. Automatic backup failed. {e:#}\nRun 'flow backup PATH' to back up manually."
            )));
        }
    }
}

pub fn run(cli: &Cli, mut store: Store) -> Result<()> {
    working::resume(&store)?;
    let before = store.head().to_owned();
    let result = dispatch(cli, &mut store);
    // Resolve the journal against the durable publication point on success
    // and error alike, including failures inside Store::persist.
    if let Err(recovery) = working::resume(&store) {
        return match result {
            Err(error) => Err(recovery.context(format!("Checkout failed ({error:#})"))),
            Ok(()) => Err(recovery),
        };
    }
    if before != store.head() {
        auto_backup(cli, Ok(&store));
    }
    result
}

fn dispatch(cli: &Cli, store: &mut Store) -> Result<()> {
    use Command::*;
    let active = store.state.active.clone();
    let ws = store.state.workspaces[&active].clone();
    let branch_head =
        |name: &str| {
            store.state.branches.get(name).cloned().with_context(|| {
                format!("Unknown branch {name}. Run 'flow branch' to list branches.")
            })
        };
    let old = || Ok::<_, anyhow::Error>(store.revision(&ws.head)?.tree);

    match &cli.command {
        Init { .. }
        | Open { .. }
        | Import { .. }
        | Recover { .. }
        | Monitor { .. }
        | Agents { .. }
        | Activity(_)
        | Replicate { .. } => {
            unreachable!()
        }
        Pack => {
            // Check the entire reference graph before reclaiming any storage.
            crate::safety::doctor(store)?;
            let [packed, revisions, operations] = store.pack_all()?;
            cli.print(
                json!({"packed":packed, "revisions":revisions,"operations":operations}),
                format!("Compacted local storage. Packed {packed} new blobs, {revisions} revisions and {operations} operations.")
            )
        }
        Doctor => {
            let report = crate::safety::doctor(store)?;
            cli.print(&report,format!("Verified {} operations, {} revisions and {} blobs across {} branches and {} workspaces.",
                report.operations, report.revisions, report.blobs, report.branches, report.workspaces))
        }
        Backup { destination } => {
            let report = crate::safety::backup(store, destination)?;
            cli.print(
                &report,
                format!(
                    "Backed up {} saved revisions to {}. Unsaved files are excluded.",
                    report.revisions,
                    destination.display()
                ),
            )
        }
        Timeline { limit } => {
            ensure!(
                (1..=10000).contains(limit),
                "Use a timeline limit from 1 to 10000."
            );
            let events = crate::safety::timeline(store, *limit)?;
            let lines = events
                .iter()
                .map(|e| format!("{}  {}  {}", e.id, e.timestamp, e.message))
                .collect::<Vec<_>>();
            cli.print(events, lines.join("\n"))
        }
        Workspace {
            action: WorkspaceCommand::Recover { name },
        } => {
            let head = crate::safety::restore_workspace(store, name)?;
            cli.print(
                json!({"name":name,"head":head}),
                format!(
                    "Recovered {name} at {head}. Run 'flow switch {name}' to see the saved files."
                ),
            )
        }
        Export { git } => {
            let result = crate::bridge::export(store, git)?;
            let mut info = format!(
                "Exported {} saved commits to {}. Unsaved edits stay in Flow.",
                result["commits"],
                git.display()
            );
            if result["workspace_branches"]
                .as_object()
                .is_some_and(|map| !map.is_empty())
            {
                info.push_str(&format!(
                    "\nAdditional workspace branches\n{}",
                    serde_json::to_string_pretty(&result["workspace_branches"])?
                ));
            }
            cli.print(result, info)
        }
        Approve { .. } | Reviews => bail!(
            "Review policy belongs to a shared server. Run this command from a server checkout."
        ),
        Status { verify } => status(cli, store, &ws, &old()?, *verify),
        Diff { verify } => diff(cli, store, &old()?, *verify),
        History { limit, path } => history(cli, store, &ws.head, *limit, path.as_deref()),
        Show { revision, path } => {
            let id = resolve(store, revision)?;
            let rev = store.revision(&id)?;
            if let Some(p) = path {
                let entry = rev.tree.get(p).context("File absent at that revision.")?;
                return show_file(cli, store, p, &entry.hash, Some(&id), None);
            }
            let before = parent_tree(store, &rev)?;
            let patch = changed(&before, &rev.tree)
                .into_iter()
                .map(|p| (p, rev.tree.get(p)))
                .collect::<std::collections::BTreeMap<_, _>>();
            let human = format!(
                "{} by {}\n{}\n{}",
                id,
                rev.author,
                rev.message,
                serde_json::to_string_pretty(&patch)?
            );
            cli.print(json!({"commit":metadata(&id,&rev),"changes":patch}), human)
        }
        Save {
            message,
            verify,
            replicate,
        } => {
            let link = hybrid::load(store)?;
            let linked = link.as_ref().is_some_and(|l| l.local_workspace == active);
            ensure!(
                !replicate || linked,
                "Connect this workspace with 'flow connect REPO --hybrid' first."
            );
            let id = save(store, &ws, &active, message, *verify)?;
            let mut data = json!({"id":id});
            let next = if *replicate {
                let result = hybrid::checkpoint(store).map_err(|err|
                    anyhow::anyhow!("Saved {id} locally. Replication failed. Retry with 'flow checkpoint'. {err:#}"))?;
                data["replication"] = result.status(store)?;
                format!("Checkpointed to {}/{}.", result.repo, result.workspace)
            } else if linked {
                "Use 'flow checkpoint' to replicate or 'flow submit --server' to publish."
                    .to_owned()
            } else {
                format!("Run 'flow submit' to integrate into {}.", ws.branch)
            };
            cli.print(data, format!("Saved {id} in {active}. {next}"))
        }
        Checkpoint => {
            let link = hybrid::checkpoint(store)?;
            cli.print(
                link.status(store)?,
                format!(
                    "Checkpointed to {}/{} at {}.",
                    link.repo, link.workspace, link.remote
                ),
            )
        }
        Restore { revision } => {
            let tree = old()?;
            require_clean(store, &tree)?;
            let id = resolve(store, revision)?;
            working::transition(store, &tree, &id, Publication::Restore)?;
            cache(store, "restored.json", &(&active, &ws.head, &id))?;
            cli.print(
                json!({"restored":id}),
                format!("Restored {id} as local edits. Check 'flow diff' before saving."),
            )
        }
        Undo => {
            let rev = store.revision(&ws.head)?;
            require_clean(store, &rev.tree)?;
            let parent = rev
                .parents
                .first()
                .context("No earlier revision to restore.")?;
            let new = store.revision(parent)?;
            let id = reconcile::record(
                store,
                vec![ws.head.clone()],
                new.tree.clone(),
                &format!("Undo {}", ws.head),
            )?;
            working::transition(store, &rev.tree, &id, Publication::Operation)?;
            store.state.workspaces.get_mut(&active).unwrap().head = id.clone();
            store.persist(&format!("Undo {} in {active}", ws.head))?;
            cli.print(
                json!({"id":id}),
                format!("Saved compensating revision {id}. Run 'flow submit' to integrate."),
            )
        }
        Connect {
            repo,
            branch,
            create,
            link,
        } if link.hybrid => hybrid::link(
            cli,
            store,
            link.config(repo, branch, &[], false, &crate::unique_workspace())?,
            *create,
        ),
        Connect {
            repo,
            branch,
            create,
            ..
        } => crate::shared::link(cli, store, repo, branch, *create),
        Disconnect if hybrid::load(store)?.is_some() => {
            ensure!(
                !crate::replication::running(&store.root)?,
                "Run 'flow replicate stop' before disconnecting."
            );
            hybrid::unlink(cli, store)
        }
        Disconnect => crate::shared::unlink(cli, store),
        Sync { server: true } | Submit { server: true, .. } => {
            let submit = matches!(cli.command, Submit { .. });
            if hybrid::load(store)?.is_some() {
                hybrid::exchange(cli, store, submit)
            } else {
                crate::shared::exchange(cli, store, submit)
            }
        }
        Submit {
            server: false,
            target,
            expected_target,
            key,
        } => {
            ensure!(key.is_none(),"Retry keys apply to server submissions only. Local submission is atomic. Omit --key.");
            let branch = target.as_ref().unwrap_or(&ws.branch);
            let current = branch_head(branch)?;
            ensure!(
                expected_target.as_ref().is_none_or(|h| *h == current),
                "The target head changed. Run 'flow status'."
            );
            require_clean(store, &old()?)?;
            let head = integrate(store, &ws.head, &current, true)?;
            if head != current {
                store.state.branches.insert(branch.clone(), head.clone());
                store.persist(&format!("Submit {active} to {branch}"))?;
            }
            cli.outcome(
                &flow_core::Outcome {
                    head: head.clone(),
                    candidate: head,
                    status: "integrated".to_owned(),
                },
                &ws.head,
            )
        }
        Sync { server: false } | Merge { .. } => {
            let source = match &cli.command {
                Merge { source } => resolve(store, source)?,
                _ => branch_head(&ws.branch)?,
            };
            let tree = old()?;
            require_clean(store, &tree)?;
            let id = integrate(store, &ws.head, &source, false)?;
            let mut new = ws.clone();
            if id != ws.head {
                working::transition(store, &tree, &id, Publication::Operation)?;
                new.head = id.clone();
                store.state.workspaces.insert(active.clone(), new.clone());
                store.persist(&format!("Merge {source} into {active}"))?;
            }
            cli.print(ws_value(&active, &new), format!("{active} is now at {id}"))
        }
        Conflicts { path, side } => {
            let list = conflicts(store)?;
            if let (Some(path), Some(side)) = (path, side) {
                let c = list
                    .iter()
                    .find(|c| &c.path == path)
                    .context("Path not in conflict list.")?;
                let hash = match side.as_str() {
                    "ours" => &c.ours,
                    "theirs" => &c.theirs,
                    _ => &c.base,
                };
                return show_file(
                    cli,
                    store,
                    path,
                    hash.as_deref().context("File absent on this side.")?,
                    None,
                    Some(side),
                );
            }
            let text = if list.is_empty() {
                "No recorded conflicts.".into()
            } else {
                format!("{}\nUse 'flow conflicts --path PATH --side ours' to inspect bytes. Reapply the desired edits in a fresh workspace on the target branch.",serde_json::to_string_pretty(&list)?)
            };
            cli.print(list, text)
        }
        Branch { name: Some(name) } => {
            validate_path(name).map_err(anyhow::Error::msg)?;
            ensure!(
                name != "HEAD"
                    && flow_local::validate_hash(name).is_err()
                    && !store.state.branches.contains_key(name),
                "Branch already exists or is reserved."
            );
            store.state.branches.insert(name.clone(), ws.head.clone());
            store.persist(&format!("Create branch {name}"))?;
            cli.print(
                json!({"name":name,"head":ws.head}),
                format!("Created {name}. Use 'flow start TASK --branch {name}' to work on it."),
            )
        }
        Branch { name: None } => {
            let rows: Vec<_> = store
                .state
                .branches
                .iter()
                .map(|(name, id)| json!({"name":name,"head":id}))
                .collect();
            let lines = store
                .state
                .branches
                .iter()
                .map(|(name, id)| {
                    format!(
                        "{} {name}  {id}",
                        if *name == ws.branch { "*" } else { " " }
                    )
                })
                .collect::<Vec<_>>();
            cli.print(rows, lines.join("\n"))
        }
        Workspaces
        | Workspace {
            action: WorkspaceCommand::List,
        } => {
            let all = &store.state.workspaces;
            let rows: Vec<_> = all.iter().map(|(name, w)| ws_value(name, w)).collect();
            let lines = all
                .iter()
                .map(|(name, w)| {
                    format!(
                        "{} {name}  {}  {}",
                        if *name == active { "*" } else { " " },
                        w.branch,
                        w.head
                    )
                })
                .collect::<Vec<_>>();
            cli.print(rows, lines.join("\n"))
        }
        Workspace {
            action: WorkspaceCommand::Remove { name },
        } => {
            ensure!(
                name != &active,
                "Switch away before removing the active workspace."
            );
            let removed = store
                .state
                .workspaces
                .remove(name)
                .context("Unknown workspace.")?;
            store.persist(&format!("Remove workspace {name}"))?;
            cli.print(
                ws_value(name, &removed),
                format!("Removed {name}. Its revisions remain available."),
            )
        }
        Start { task, branch }
        | Workspace {
            action: WorkspaceCommand::Create { name: task, branch },
        } => {
            let start = matches!(cli.command, Start { .. });
            let name = if start {
                crate::slug(task)?
            } else {
                task.to_owned()
            };
            validate_name(&name).map_err(anyhow::Error::msg)?;
            // The local store also uses path rules (including reserved names).
            validate_path(&name).map_err(anyhow::Error::msg)?;
            ensure!(
                !store.state.workspaces.contains_key(&name),
                "Workspace exists. Use 'flow switch {name}'."
            );
            let target = branch.as_ref().unwrap_or(&ws.branch);
            let target_head = branch_head(target)?;
            let head = if branch.is_some()
                || (start && reconcile::contains(store, &target_head, &ws.head)?)
            {
                target_head
            } else {
                ws.head.clone()
            };
            let new = flow_local::Workspace {
                branch: target.clone(),
                head,
            };
            if start {
                let tree = old()?;
                require_clean(store, &tree)?;
                working::switch(store, &tree, &new.head, &name)?;
                store.state.active = name.clone();
            }
            store.state.workspaces.insert(name.clone(), new.clone());
            store.persist(&format!("Create workspace {name}"))?;
            let message = if start {
                format!("Started {name} at {}", new.head)
            } else {
                format!("Created {name}. Run 'flow switch {name}'.")
            };
            cli.print(ws_value(&name, &new), message)
        }
        Switch { name } => {
            let new = store
                .state
                .workspaces
                .get(name)
                .context("Unknown workspace. Run 'flow workspaces'.")?
                .clone();
            let tree = old()?;
            require_clean(store, &tree)?;
            working::switch(store, &tree, &new.head, name)?;
            store.state.active = name.clone();
            store.persist(&format!("Switch to {name}"))?;
            cli.print(
                ws_value(name, &new),
                format!("Switched to {name} at {}", new.head),
            )
        }
    }
}
