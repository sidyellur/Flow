//! Crash recovery for replacing a saved working tree. The ordinary Store lock
//! spans preparation, installation and publication. The journal references
//! immutable revisions, and never contains caller-supplied filesystem paths.
use super::*;
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;

#[derive(Serialize, Deserialize)]
pub enum Publication {
    Operation,
    Restore,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    previous: String,
    target: String,
    publication: Publication,
}

fn directory(store: &Store) -> PathBuf {
    store.root.join(".flow/checkout-v1")
}

fn sync(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

pub fn transition(store: &Store, old: &Tree, target: &str, publication: Publication) -> Result<()> {
    transition_to(store, old, target, &store.state.active, publication)
}

pub fn switch(store: &Store, old: &Tree, target: &str, workspace: &str) -> Result<()> {
    transition_to(store, old, target, workspace, Publication::Operation)
}

fn transition_to(
    store: &Store,
    old: &Tree,
    target: &str,
    workspace: &str,
    publication: Publication,
) -> Result<()> {
    let new = store.revision(target)?.tree;
    // Local merge, restore or undo can introduce paths that aren't in the
    // linked view. Check the destination before changing the working tree.
    let paths = sparse_for(store, workspace)?;
    if !paths.is_empty() {
        for path in new.keys() {
            ensure!(
                selected(path, &paths),
                "{path} is outside your sparse selection. Use a different workspace."
            );
        }
    }
    let dir = directory(store);
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    let intent = Intent {
        previous: store.head().to_owned(),
        target: target.to_owned(),
        publication,
    };
    install(store, old, &new, &dir, || {
        let mut file = File::create_new(dir.join("preparing"))?;
        serde_json::to_writer(&file, &intent)?;
        file.flush()?;
        file.sync_all()?;
        fs::rename(dir.join("preparing"), dir.join("intent"))?;
        sync(&dir)?;
        sync(dir.parent().unwrap())
    })
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

// A directory may still be an old file, or may have been rolled back already.
// Never follow an ancestor link while probing a partially installed tree.
fn leaf(root: &Path, path: &str) -> Result<Option<fs::Metadata>> {
    for (i, _) in path.match_indices('/') {
        if !metadata(&root.join(&path[..i]))?.is_some_and(|m| m.is_dir()) {
            return Ok(None);
        }
    }
    metadata(&root.join(path))
}

#[cfg(unix)]
fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

#[cfg(not(unix))]
fn same_file(_: &fs::Metadata, _: &fs::Metadata) -> bool {
    // File identity is not portable. The content comparison is mandatory.
    true
}

fn matches(file: &Path, path: &str, m: &fs::Metadata, expected: &Entry) -> Result<bool> {
    let kind = mode(m, path)?;
    Ok(kind == expected.mode
        && blake3::hash(&content(file, path, kind, m.len())?)
            .to_hex()
            .as_str()
            == expected.hash)
}

fn rollback(root: &Path, dir: &Path, old: &Tree, new: &Tree) -> Result<()> {
    let stage = dir.join("stage");
    let backup = dir.join("backup");
    for folder in [&stage, &backup] {
        ensure!(
            fs::symlink_metadata(folder)?.is_dir(),
            "missing or unsafe checkout data"
        );
    }
    // Only detach an installed link if its recorded contents are still intact.
    // A user may have resumed editing between the interruption and this retry.
    for (path, entry) in new {
        if old.get(path) == Some(entry) {
            continue;
        }
        let Some(current) = leaf(root, path)? else {
            continue;
        };
        let staged = leaf(&stage, path)?.context("missing staged file")?;
        if current.is_dir() || !same_file(&current, &staged) {
            continue;
        }
        let file = root.join(path);
        ensure!(
            matches(&file, path, &current, entry)?,
            "Local edits at {path}. Move that file aside and retry to finish recovery."
        );
        fs::remove_file(&file)?;
        for parent in file.ancestors().skip(1) {
            if parent == root || fs::remove_dir(parent).is_err() {
                break;
            }
        }
    }
    // A kill can land between mkdir and the first link, or between unlink
    // and rmdir on a previous recovery attempt. Remove only empty directories
    // created in place of a backed-up file. Never follow links or recurse
    // through unknown working files.
    let mut directories = BTreeSet::new();
    for path in new.keys() {
        let mut replaced = false;
        for (end, _) in path.match_indices('/') {
            let parent = &path[..end];
            if !replaced && old.contains_key(parent) && leaf(&backup, parent)?.is_some() {
                replaced = true;
            }
            if replaced {
                directories.insert(parent);
            }
        }
    }
    for path in directories.into_iter().rev() {
        if leaf(root, path)?.is_some_and(|m| m.is_dir()) {
            fs::remove_dir(root.join(path)).with_context(|| {
                format!("Move local files out of {path} and retry to finish recovery.")
            })?;
        }
    }
    // A missing backup means the original was never moved. Preserve backup
    // links until all restores have succeeded so this pass is itself restartable.
    for (path, entry) in old {
        if new.get(path) == Some(entry) {
            continue;
        }
        let Some(original) = leaf(&backup, path)? else {
            continue;
        };
        ensure!(
            original.is_file() || original.is_symlink(),
            "invalid backup for {path}"
        );
        let file = root.join(path);
        if let Some(current) = leaf(root, path)? {
            if same_file(&current, &original) && matches(&file, path, &current, entry)? {
                continue;
            }
            bail!("Local edits at {path}. Move that path aside and retry to finish recovery.");
        }
        destination(root, path, &Tree::new())?;
        fs::create_dir_all(file.parent().unwrap())?;
        fs::hard_link(backup.join(path), file).with_context(|| format!("restoring {path}"))?;
    }
    Ok(())
}

impl Intent {
    fn published(&self, store: &Store) -> Result<bool> {
        let head = store.published_head()?;
        let op = store.operation(&head)?;
        let active = &op.state.active;
        let revision = &op.state.workspaces[active].head;
        if head != self.previous {
            ensure!(
                matches!(self.publication, Publication::Operation)
                    && op.previous.as_ref() == Some(&self.previous)
                    && revision == &self.target,
                "checkout journal does not match the published operation"
            );
            return Ok(true);
        }
        if matches!(self.publication, Publication::Restore) {
            let hint = crate::offline::cached::<(String, String, String)>(store, "restored.json")?;
            return Ok(hint.is_some_and(|(name, old, new)| {
                name == *active && old == *revision && new == self.target
            }));
        }
        Ok(false)
    }
}

/// Resolve pending work both on open and before releasing the original lock.
/// The directory has three phases: preparation, intent, and cleanup. Retire
/// the intent atomically before deleting any files needed by rollback.
pub fn resume(store: &Store) -> Result<()> {
    let dir = directory(store);
    let Some(meta) = metadata(&dir)? else {
        return Ok(());
    };
    ensure!(meta.is_dir(), "unsafe checkout journal");
    let journal = dir.join("intent");
    let finished = dir.join("finished");
    if let Some(m) = metadata(&journal)? {
        ensure!(m.is_file() && m.len() <= 1024, "invalid checkout journal");
        let intent: Intent = serde_json::from_slice(&fs::read(&journal)?)?;
        if !intent.published(store)? {
            let state = store.operation(&intent.previous)?.state;
            let old = store.revision(&state.workspaces[&state.active].head)?.tree;
            let new = store.revision(&intent.target)?.tree;
            rollback(&store.root, &dir, &old, &new)
                .context("Could not complete checkout recovery. Originals remain in .flow/checkout-v1/backup")?;
            discard_index(store);
            let _ = crate::monitor::begin(store);
        }
        fs::rename(&journal, &finished)?;
        sync(&dir)?;
    }
    let complete = metadata(&finished)?.is_some_and(|m| m.is_file());
    for name in ["backup", "stage"] {
        let path = dir.join(name);
        if let Some(m) = metadata(&path)? {
            ensure!(m.is_dir(), "unsafe checkout directory");
            ensure!(
                complete || name == "stage" || fs::read_dir(&path)?.next().is_none(),
                "missing checkout journal. Inspect .flow/checkout-v1/backup"
            );
            fs::remove_dir_all(path)?;
        }
    }
    for path in [finished, dir.join("preparing")] {
        if metadata(&path)?.is_some() {
            fs::remove_file(path)?;
        }
    }
    fs::remove_dir(&dir)?;
    sync(dir.parent().unwrap())
}
