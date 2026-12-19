//! One checked out view. Keep the server URL for comparison only. Never
//! forward credentials to a URL chosen by a repository or workspace.
use std::{
    collections::BTreeSet,
    env,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use flow_client::{ApiError, Repository};
use flow_core::{Conflict, Outcome, Patch, Revision, Save, SyncRequest, Workspace};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tempfile::NamedTempFile;

use crate::{
    server,
    tree::{self, Manifest},
    working, Cli,
};

#[derive(Serialize, Deserialize)]
pub struct State {
    pub repo: String,
    server: String,
    pub workspace: Workspace,
    #[serde(default)]
    pub activation: String,
    files: Manifest,
    /// Files explicitly restored from history remain visible even under new ignore rules.
    #[serde(default)]
    restored: Manifest,
    pub outcome: Option<Outcome>,
    pub last_target: Option<String>,
    pub conflicts: Vec<Conflict>,
}

pub struct Local {
    pub root: PathBuf,
    pub state: State,
    _lock: File,
}

pub fn retry_key(prefix: &str, input: &impl Serialize) -> Result<String> {
    Ok(format!(
        "{prefix}-{}",
        tree::digest(&serde_json::to_vec(input)?)
    ))
}

/// A criss-cross history can have several best ancestors. Keep both heads
/// usable for inspection and workspace creation without inventing a base.
pub fn common_base(api: &Repository, head: &str, target: &str) -> Result<Option<String>> {
    if head == target {
        return Ok(Some(target.to_owned()));
    }
    match api.merge_base(head, target) {
        Ok(revision) => Ok(Some(revision.id)),
        Err(err)
            if err
                .downcast_ref::<ApiError>()
                .is_some_and(|api| api.detail.code == "ambiguous_base") =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn lock(meta: &Path) -> Result<File> {
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(meta.join("lock"))?;
    lock.try_lock()
        .context("another Flow command is active. Retry when it finishes.")?;
    Ok(lock)
}

impl Local {
    pub fn init(root: &Path, repo: &str, api: &Repository, workspace: &Workspace) -> Result<Self> {
        let root = fs::canonicalize(root)?;
        let meta = root.join(".flow");
        fs::create_dir(&meta)?;
        let mut local = Local {
            root,
            _lock: lock(&meta)?,
            state: State {
                repo: repo.into(),
                server: server(),
                workspace: workspace.clone(),
                activation: String::new(),
                files: Manifest::new(),
                restored: Manifest::new(),
                outcome: None,
                last_target: None,
                conflicts: Vec::new(),
            },
        };
        local.switch(api, workspace)?;
        Ok(local)
    }

    pub fn find() -> Result<Self> {
        let dir = env::current_dir()?;
        let root = dir
            .ancestors()
            .find(|p| p.join(".flow").exists())
            .context("no workspace found. Run 'flow init REPO' or 'flow open REPO' first.")?;
        let meta = root.join(".flow");
        ensure!(
            !meta.is_symlink()
                && !meta.join("lock").is_symlink()
                && !meta.join("state.json").is_symlink(),
            "invalid .flow metadata link. Open a clean workspace elsewhere."
        );
        let guard = lock(&meta)?;
        // A streaming JSON parser over an unbuffered file issues one read
        // per byte of the manifest. Parse the local snapshot in memory.
        let bytes = fs::read(meta.join("state.json"))
            .context("missing .flow/state.json. Reopen the project in a new directory.")?;
        let state: State = serde_json::from_slice(&bytes)?;
        ensure!(
            state.server == server(),
            "FLOW_URL differs from this checkout. Use the original server or open a new checkout."
        );
        for path in state.files.keys().chain(state.restored.keys()) {
            flow_core::validate_path(path).map_err(anyhow::Error::msg)?;
            ensure!(
                working::selected(path, &state.workspace.paths),
                "unexpected path outside sparse selection: {path}"
            );
        }
        Ok(Self {
            root: root.to_owned(),
            state,
            _lock: guard,
        })
    }

    pub fn persist(&self) -> Result<()> {
        let meta = self.root.join(".flow");
        let file = NamedTempFile::new_in(&meta)?;
        let mut output = BufWriter::new(file.as_file());
        serde_json::to_writer(&mut output, &self.state)?;
        output.flush()?;
        drop(output);
        file.as_file().sync_all()?;
        file.persist(meta.join("state.json"))?;
        Ok(())
    }

    pub fn record<T>(&mut self, result: Result<T>) -> Result<T> {
        if let Err(err) = &result {
            if let Some(api) = err.downcast_ref::<ApiError>() {
                if !api.detail.conflicts.is_empty() {
                    self.state.conflicts.clone_from(&api.detail.conflicts);
                    self.state.outcome = None;
                    self.state.last_target = None;
                    self.persist()?;
                }
            }
        } else {
            self.state.conflicts.clear();
        }
        result
    }

    fn scan(&self) -> Result<Manifest> {
        let state = &self.state;
        if state.restored.is_empty() {
            return tree::scan(&self.root, &state.workspace.paths, &state.files);
        }
        let mut tracked = state.files.clone();
        tracked.extend(state.restored.clone());
        tree::scan(&self.root, &state.workspace.paths, &tracked)
    }

    pub fn clean(&self) -> Result<()> {
        if let Some(path) = tree::changed(&self.state.files, &self.scan()?).first() {
            anyhow::bail!("local edits at {path}. Save or move them before continuing.");
        }
        Ok(())
    }

    fn checkout(&self, api: &Repository, head: &str, paths: &[String]) -> Result<Manifest> {
        self.clean()?;
        let mut manifest = Manifest::new();
        if paths.is_empty() {
            manifest = api.tree(head, None)?;
        } else {
            for path in paths {
                manifest.extend(api.tree(head, Some(path))?);
            }
        }
        tree::checkout(
            &self.root,
            &self.state.workspace.paths,
            paths,
            &self.state.files,
            &manifest,
            |_, hash| api.blob(hash),
        )?;
        Ok(manifest)
    }

    pub fn switch(&mut self, api: &Repository, workspace: &Workspace) -> Result<()> {
        self.state.files = self.checkout(api, &workspace.head, &workspace.paths)?;
        // A name and revision pair can recur after deleting a workspace.
        // Keep retries stable only within this checkout activation.
        self.state.activation = uuid::Uuid::new_v4().to_string();
        self.state.workspace = workspace.clone();
        self.state.restored.clear();
        self.state.outcome = None;
        self.state.last_target = None;
        self.state.conflicts.clear();
        self.persist()
    }

    pub fn restore(&mut self, api: &Repository, head: &str) -> Result<()> {
        // Keep the old manifest so the user can inspect the diff before saving.
        let mut restored = self.checkout(api, head, &self.state.workspace.paths)?;
        restored.retain(|path, _| !self.state.files.contains_key(path));
        self.state.restored = restored;
        self.persist()
    }

    pub fn sync(&mut self, api: &Repository, at: String) -> Result<Workspace> {
        let ws = &self.state.workspace;
        let active = api.workspace(&ws.name)?;
        ensure!(
            active.head == ws.head,
            "workspace moved on the server. Run 'flow switch {}' to load its latest save.",
            ws.name
        );
        let mut request = SyncRequest {
            expected_head: ws.head.clone(),
            at,
            key: String::new(),
        };
        request.key = retry_key("sync", &(&self.state.activation, &ws.name, &request))?;
        let workspace = self.record(api.sync(&ws.name, &request))?;
        self.switch(api, &workspace)?;
        Ok(workspace)
    }

    pub fn save(&mut self, api: &Repository, message: &str) -> Result<Revision> {
        let ws = &self.state.workspace;
        let files = self.scan()?;
        let mut changes = Patch::new();
        // File modes describe the tree, while downloads and uploads use the
        // content ID alone. A chmod can reuse the original object.
        let mut available = self
            .state
            .files
            .values()
            .map(|id| tree::entry(id).map(|entry| entry.hash))
            .collect::<Result<BTreeSet<_>>>()?;
        for path in tree::changed(&self.state.files, &files) {
            let value = files.get(path);
            if let Some(id) = value {
                let entry = tree::entry(id)?;
                if available.insert(entry.hash.clone()) {
                    let data = working::read(&self.root, path)?;
                    ensure!(
                        tree::digest(&data) == entry.hash,
                        "{path} changed during save. Retry."
                    );
                    ensure!(
                        api.upload(data)?.hash == entry.hash,
                        "server blob mismatch for {path}. Check server storage."
                    );
                }
            }
            changes.insert(path.into(), value.cloned());
        }
        ensure!(
            !changes.is_empty(),
            "no local edits to save. Run 'flow status'."
        );
        let mut request = Save {
            checkpoint: None,
            workspace: ws.name.clone(),
            message: message.into(),
            changes,
            key: String::new(),
            expected_head: ws.head.clone(),
        };
        request.key = retry_key("save", &(&self.state.activation, &request))?;
        let result = api.save(&request)?;
        self.state.workspace.head.clone_from(&result.id);
        self.state.files = files;
        self.state.restored.clear();
        self.state.conflicts.clear();
        self.state.outcome = None;
        self.state.last_target = None;
        self.persist()?;
        Ok(result)
    }

    pub fn status(&self, cli: &Cli, api: &Repository, target: String) -> Result<()> {
        let ws = &self.state.workspace;
        let files = self.scan()?;
        let paths = tree::changed(&self.state.files, &files);
        let mut output = format!(
            "Workspace {} at {}\nTarget {} at {}\n",
            ws.name, ws.head, ws.branch, target
        );
        let base = common_base(api, &ws.head, &target)?;
        let mut overlap = BTreeSet::new();
        let behind = match base.as_deref() {
            None => None,
            Some(id) if id == target => Some(0),
            Some(id) => {
                let upstream = api.diff(id, &target)?;
                overlap.extend(
                    paths
                        .iter()
                        .filter(|p| upstream.contains_key(**p))
                        .map(|p| p.to_string()),
                );
                if id != ws.head {
                    overlap.extend(
                        api.diff(id, &ws.head)?
                            .into_iter()
                            .filter(|(path, hash)| {
                                upstream.get(path).is_some_and(|other| other != hash)
                            })
                            .map(|(path, _)| path),
                    );
                }
                Some(upstream.len())
            }
        };
        if let Some(count) = behind {
            output.push_str(&format!(
                "{count} changed paths on target since common base.\n"
            ));
        } else {
            output.push_str(&flow_core::ErrorResponse::ambiguous_base().message);
            output.push('\n');
        }
        if !overlap.is_empty() {
            output.push_str("Possible overlap with target (merge may still succeed):\n");
            for path in &overlap {
                output.push_str(&format!("  {path}\n"));
            }
        }
        let remote = api.workspace(&ws.name)?;
        if remote.head != ws.head {
            output.push_str(&format!("Workspace now at {} on server. After saving local files elsewhere, run 'flow switch {}'.\n",remote.head,ws.name));
        }
        let phase = if base.is_none() || !self.state.conflicts.is_empty() {
            "conflict"
        } else if base.as_ref() == Some(&ws.head) {
            "integrated"
        } else if let Some(result) = self
            .state
            .outcome
            .as_ref()
            .filter(|_| self.state.last_target.as_ref() == Some(&ws.branch))
        {
            &result.status
        } else {
            "saved"
        };
        output.push_str(&format!("Revision status: {phase}"));
        if let Some(result) = &self.state.outcome {
            output.push_str(&format!(
                "\nLast submission to {}: {} ({})",
                self.state.last_target.as_ref().unwrap_or(&ws.branch),
                result.status,
                result.candidate
            ));
        }
        let stale = phase == "pending_review"
            && self
                .state
                .outcome
                .as_ref()
                .is_some_and(|outcome| outcome.head != target);
        if stale {
            output.push_str("\nTarget moved since review began. Use 'flow submit --key NEW_UNIQUE_KEY' to refresh the proposal.");
        }
        if !self.state.conflicts.is_empty() {
            output.push_str(". Run 'flow conflicts'.");
        }
        let mut changes = Vec::new();
        for path in paths {
            let kind = match (
                self.state.files.contains_key(path),
                files.contains_key(path),
            ) {
                (false, _) => "added",
                (_, false) => "deleted",
                _ => "modified",
            };
            changes.push(json!({"path":path,"kind":kind}));
            output.push_str(&format!("\n  {kind}  {path}"));
        }
        if changes.is_empty() {
            output.push_str("\nNo local edits.");
            if behind.is_some_and(|count| count > 0) {
                output.push_str(" Use 'flow sync' to pick up target edits.");
            }
        } else {
            output.push_str("\nUnsaved edits. Run 'flow save MESSAGE'.");
        }
        cli.print(json!({"workspace":ws,"remote_head":remote.head,"target_head":target,"merge_base":base,"ambiguous_base":base.is_none(),
             "target_changed_paths":behind,"overlaps":overlap,"status":phase,"local_changes":changes,"last_submission":self.state.outcome,"last_target":self.state.last_target,
             "conflicts":self.state.conflicts,"stale_review":stale}),output)
    }

    pub fn diff(&self, cli: &Cli, api: &Repository) -> Result<()> {
        let files = self.scan()?;
        let mut output = String::new();
        let mut changes = Vec::new();
        for path in tree::changed(&self.state.files, &files) {
            let before = self.state.files.get(path);
            let after = files.get(path);
            let old = before.map(|id| tree::entry(id)).transpose()?;
            let new = after.map(|id| tree::entry(id)).transpose()?;
            let a = if let Some(entry) = &old {
                let bytes = api.blob(&entry.hash)?;
                ensure!(
                    tree::digest(&bytes) == entry.hash,
                    "server blob mismatch for {path}"
                );
                bytes
            } else {
                Vec::new()
            };
            let b = if let Some(entry) = &new {
                let bytes = working::read(&self.root, path)?;
                ensure!(
                    tree::digest(&bytes) == entry.hash,
                    "{path} changed during diff. Retry."
                );
                bytes
            } else {
                Vec::new()
            };
            let action = if before.is_none() {
                "Added"
            } else if after.is_none() {
                "Deleted"
            } else {
                "Modified"
            };
            let patch = match (std::str::from_utf8(&a), std::str::from_utf8(&b)) {
                (Ok(a), Ok(b))
                    if a.len() + b.len() <= 262144 && !a.contains('\0') && !b.contains('\0') =>
                {
                    diffy::create_patch(a, b).to_string()
                }
                _ => "Binary or large file\n".to_string(),
            };
            output.push_str(&format!(
                "{action} {path}  {:06o} -> {:06o}\n{patch}",
                old.map_or(0, |e| e.mode),
                new.map_or(0, |e| e.mode),
            ));
            changes.push(json!({"path":path,"from":before,"to":after,"patch":patch}));
        }
        if changes.is_empty() {
            output.push_str("No local edits.");
        }
        cli.print(changes, output.trim_end())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_restore_remains_visible_despite_new_ignore_rules() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join(".flow")).unwrap();
        fs::write(root.join(".flowignore"), "target/").unwrap();
        fs::create_dir(root.join("target")).unwrap();
        let state = State {
            repo: "demo".into(),
            server: "http://localhost".into(),
            workspace: Workspace {
                name: "demo".into(),
                owner: "test".into(),
                branch: "main".into(),
                base: "head".into(),
                head: "head".into(),
                paths: Vec::new(),
            },
            activation: "session".into(),
            files: tree::scan(root, &[], &Manifest::new()).unwrap(),
            restored: Manifest::from([("target/result".into(), tree::digest(b"restored"))]),
            outcome: None,
            last_target: None,
            conflicts: Vec::new(),
        };
        let local = Local {
            root: root.to_owned(),
            state,
            _lock: lock(&root.join(".flow")).unwrap(),
        };
        fs::write(root.join("target/result"), b"restored").unwrap();
        fs::write(root.join("target/ignored"), b"ignore").unwrap();
        let files = local.scan().unwrap();
        assert!(files.contains_key("target/result"));
        assert!(!files.contains_key("target/ignored"));
        assert!(local.clean().is_err());
    }
}
