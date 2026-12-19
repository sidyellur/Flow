//! Three-way integration for immutable local snapshots. The caller publishes
//! the returned revision only after a successful checkout or submit.
use anyhow::{bail, ensure, Result};
use flow_core::{
    merge::{self, Relation},
    Conflict, ErrorResponse, Patch,
};
use flow_local::{Entry, Revision, Store, Tree};
use std::collections::HashSet;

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

struct Local<'a> {
    store: &'a Store,
    base: &'a Tree,
}

impl merge::Storage for Local<'_> {
    type Error = anyhow::Error;

    async fn base(&mut self, path: &str) -> Result<Option<Entry>> {
        Ok(self.base.get(path).cloned())
    }

    async fn blob(&mut self, hash: &str) -> Result<Vec<u8>> {
        self.store.blob(hash)
    }

    async fn put(&mut self, bytes: Vec<u8>) -> Result<String> {
        self.store.put_blob(&bytes)
    }

    fn invalid(message: String) -> anyhow::Error {
        anyhow::Error::msg(message)
    }
}

pub(crate) fn merge_trees(
    store: &Store,
    base: &Tree,
    ours: &Tree,
    theirs: &Tree,
) -> Result<(Tree, Vec<Conflict>)> {
    let patch = |side: &Tree| -> Patch {
        changed(base, side)
            .into_iter()
            .map(|p| (p.into(), side.get(p).map(Entry::encode)))
            .collect()
    };
    let outcome = futures_executor::block_on(merge::reconcile(
        &mut Local { store, base },
        patch(ours),
        patch(theirs),
    ))?;
    let mut tree = ours.clone();
    match outcome {
        merge::Outcome::Conflicts(conflicts) => Ok((tree, conflicts)),
        merge::Outcome::Merged(edits) => {
            for (path, entry) in edits {
                if let Some(entry) = entry {
                    tree.insert(path, Entry::decode(&entry).map_err(anyhow::Error::msg)?);
                } else {
                    tree.remove(&path);
                }
            }
            Ok((tree, vec![]))
        }
    }
}

pub enum ResultHead {
    Ready(String),
    Conflicts(Vec<Conflict>),
}

pub fn merge(store: &Store, ours: &str, theirs: &str, submitting: bool) -> Result<ResultHead> {
    let (first, second) = if submitting {
        (theirs, ours)
    } else {
        (ours, theirs)
    };
    let common = match merge::walk(first, second, |id| store.summary(id).map(|r| r.parents))? {
        Relation::Integrated => return Ok(ResultHead::Ready(first.into())),
        Relation::FastForward => return Ok(ResultHead::Ready(second.into())),
        Relation::Unrelated => bail!("The revisions have unrelated histories."),
        Relation::Ambiguous => None,
        Relation::Diverged(base) => Some(base),
    };
    let left = store.revision(first)?.tree;
    let right = store.revision(second)?.tree;
    // Two opposite merges can have the exact same files and modes. Join
    // their history without choosing either of several incomparable bases.
    let tree = if left == right {
        left
    } else {
        let common = common.ok_or_else(|| flow_client::ApiError {
            status: 409,
            detail: ErrorResponse::ambiguous_base(),
        })?;
        let (tree, mut conflicts) =
            merge_trees(store, &store.revision(&common)?.tree, &left, &right)?;
        if !conflicts.is_empty() {
            if submitting {
                merge::swap_sides(&mut conflicts);
            }
            return Ok(ResultHead::Conflicts(conflicts));
        }
        tree
    };
    crate::working::check_snapshot(store, &tree)?;
    Ok(ResultHead::Ready(record(
        store,
        vec![first.into(), second.into()],
        tree,
        &format!("Merge {second}"),
    )?))
}
