//! Three-way integration for immutable local snapshots. The caller publishes
//! the returned revision only after a successful checkout or submit.
use anyhow::{bail, ensure, Context, Result};
use flow_core::{merge_bytes, Conflict};
use flow_local::{Entry, Revision, Store, Tree, SYMLINK};
use std::collections::{BTreeMap, BTreeSet, HashSet};

pub fn changed<'a>(old: &'a Tree, new: &'a Tree) -> Vec<&'a str> {
    use std::cmp::Ordering;
    // Both trees are sorted. Walk each once instead of looking every key
    // up in both trees, and allocate only for paths which actually changed.
    let mut paths = Vec::new();
    let mut left = old.iter().peekable();
    let mut right = new.iter().peekable();
    while let (Some(&(a, before)), Some(&(b, after))) = (left.peek(), right.peek()) {
        match a.cmp(b) {
            Ordering::Less => {
                paths.push(a.as_str());
                left.next();
            }
            Ordering::Greater => {
                paths.push(b.as_str());
                right.next();
            }
            Ordering::Equal => {
                if before != after {
                    paths.push(a.as_str());
                }
                left.next();
                right.next();
            }
        }
    }
    paths.extend(left.chain(right).map(|(key, _)| key.as_str()));
    paths
}

pub fn record(store: &Store, parents: Vec<String>, tree: Tree, message: &str) -> Result<String> {
    ensure!(
        !message.trim().is_empty() && message.len() <= 16384 && !message.contains('\0'),
        "Enter a message between 1 byte and 16 KiB."
    );
    let author = match std::env::var("FLOW_AUTHOR") {
        Ok(name) if crate::bridge::valid_author(&name) => name,
        Err(std::env::VarError::NotPresent) => std::env::var("USER")
            .ok()
            .filter(|name| crate::bridge::valid_author(name))
            .unwrap_or_else(|| "local".to_owned()),
        _ => bail!("Invalid FLOW_AUTHOR. Use a plain name or Name <email>."),
    };
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    store.put_revision(&Revision {
        parents,
        author,
        timestamp,
        message: message.into(),
        tree,
        git: None,
    })
}

pub fn contains(store: &Store, head: &str, ancestor: &str) -> Result<bool> {
    let mut todo = vec![head.to_owned()];
    let mut seen = HashSet::new();
    while let Some(id) = todo.pop() {
        if id == ancestor {
            return Ok(true);
        }
        if seen.insert(id.clone()) {
            todo.extend(store.summary(&id)?.parents);
        }
    }
    Ok(false)
}

// Propagate reachability from each tip over both parents. For a unique
// merge base, only one common ancestor can have no common child.
fn base(store: &Store, ours: &str, theirs: &str) -> Result<String> {
    if ours == theirs {
        return Ok(ours.to_owned());
    }
    let mut graph = BTreeMap::new();
    for (tip, flag, other) in [(ours, 1, theirs), (theirs, 2, ours)] {
        let mut todo = vec![tip.to_owned()];
        while let Some(id) = todo.pop() {
            if id == other {
                return Ok(id);
            }
            let (flags, parents) = match graph.entry(id) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => {
                    let parents = store.summary(e.key())?.parents;
                    e.insert((0, parents))
                }
            };
            if *flags & flag == 0 {
                *flags |= flag;
                todo.extend(parents.iter().cloned());
            }
        }
    }
    let mut common: BTreeSet<_> = graph
        .iter()
        .filter(|(_, (f, _))| *f == 3)
        .map(|(id, _)| id)
        .collect();
    for (_, parents) in graph.values().filter(|(f, _)| *f == 3) {
        for parent in parents {
            common.remove(parent);
        }
    }
    ensure!(
        common.len() <= 1,
        "Multiple merge bases. Reapply the edits in a fresh workspace."
    );
    common
        .first()
        .map(|s| s.to_string())
        .context("The revisions have unrelated histories.")
}

fn conflict(path: &str, kind: &str, base: &Tree, ours: &Tree, theirs: &Tree) -> Conflict {
    let hash = |tree: &Tree| tree.get(path).map(|e| e.hash.clone());
    Conflict {
        path: path.into(),
        kind: kind.into(),
        base: hash(base),
        ours: hash(ours),
        theirs: hash(theirs),
    }
}

pub(crate) fn merge_trees(
    store: &Store,
    base: &Tree,
    ours: &Tree,
    theirs: &Tree,
) -> Result<(Tree, Vec<Conflict>)> {
    let mut tree = ours.clone();
    let mut conflicts = Vec::new();
    for path in changed(base, theirs) {
        let (b, o, t) = (base.get(path), ours.get(path), theirs.get(path));
        if o == t {
            continue;
        }
        let err = |kind| conflict(path, kind, base, ours, theirs);
        if o == b {
            if let Some(entry) = t {
                tree.insert(path.into(), entry.clone());
            } else {
                tree.remove(path);
            }
            continue;
        }
        let (Some(b), Some(o), Some(t)) = (b, o, t) else {
            conflicts.push(err(if b.is_none() {
                "add_add"
            } else {
                "delete_edit"
            }));
            continue;
        };
        if [b, o, t].iter().any(|entry| entry.mode == SYMLINK) {
            conflicts.push(err("symlink_or_type"));
            continue;
        }
        let mode = if o.mode == b.mode { t.mode } else { o.mode };
        let hash = if o.hash == b.hash {
            t.hash.clone()
        } else if t.hash == b.hash || o.hash == t.hash {
            o.hash.clone()
        } else {
            match merge_bytes(
                Some(&store.blob(&b.hash)?),
                Some(&store.blob(&o.hash)?),
                Some(&store.blob(&t.hash)?),
            ) {
                Ok(Some(bytes)) => store.put_blob(&bytes)?,
                Ok(None) => bail!("Unexpected deletion in a text merge"),
                Err(kind) => {
                    conflicts.push(err(kind));
                    continue;
                }
            }
        };
        tree.insert(path.into(), Entry { hash, mode });
    }
    let mut collisions = BTreeSet::new();
    for path in tree.keys() {
        for (at, _) in path.match_indices('/') {
            if tree.contains_key(&path[..at]) {
                collisions.insert(&path[..at]);
                collisions.insert(path.as_str());
            }
        }
    }
    for p in collisions {
        conflicts.push(conflict(p, "file_directory", base, ours, theirs));
    }
    Ok((tree, conflicts))
}

pub enum ResultHead {
    Ready(String),
    Conflicts(Vec<Conflict>),
}

pub fn merge(store: &Store, ours: &str, theirs: &str, submitting: bool) -> Result<ResultHead> {
    let common = base(store, ours, theirs)?;
    if common == ours {
        return Ok(ResultHead::Ready(theirs.into()));
    }
    if common == theirs {
        return Ok(ResultHead::Ready(ours.into()));
    }
    let (tree, conflicts) = merge_trees(
        store,
        &store.revision(&common)?.tree,
        &store.revision(ours)?.tree,
        &store.revision(theirs)?.tree,
    )?;
    if !conflicts.is_empty() {
        return Ok(ResultHead::Conflicts(conflicts));
    }
    crate::working::check_snapshot(store, &tree)?;
    let (first, second) = if submitting {
        (theirs, ours)
    } else {
        (ours, theirs)
    };
    Ok(ResultHead::Ready(record(
        store,
        vec![first.into(), second.into()],
        tree,
        &format!("Merge {second}"),
    )?))
}
