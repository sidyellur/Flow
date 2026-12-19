//! Each directory is an immutable map of immediate children. Updating a leaf
//! rewrites only its ancestors. Work is proportional to the fanout of those
//! directories, so very wide flat directories remain a pathological case.
use anyhow::{bail, ensure, Context, Result};
use flow_core::{validate_path, Patch, Tree};
use serde::{Deserialize, Serialize};
use sqlx::{types::Json, PgConnection, QueryBuilder};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Entry {
    Blob(String),
    Dir(String),
}

type Directory = BTreeMap<String, Entry>;
type Nodes = BTreeMap<String, Directory>;

// The ordered map fixes key order across PostgreSQL JSONB round trips.
fn digest(dir: &Directory) -> Result<String> {
    let mut h = blake3::Hasher::new();
    h.update(b"flow-directory-v1\0");
    h.update(&serde_json::to_vec(dir)?);
    Ok(h.finalize().to_hex().to_string())
}

// One batch per level, including when two revisions share subtrees.
async fn load<'a>(
    conn: &mut PgConnection,
    repo: &str,
    ids: impl Iterator<Item = &'a String>,
    nodes: &mut Nodes,
) -> Result<()> {
    let wanted = ids
        .filter(|id| !nodes.contains_key(*id))
        .collect::<BTreeSet<_>>();
    if wanted.is_empty() {
        return Ok(());
    }
    let rows: Vec<(String, Json<Directory>)> =
        sqlx::query_as("SELECT hash, entries FROM flow_trees WHERE repo = $1 AND hash = ANY($2)")
            .bind(repo)
            .bind(wanted.iter().copied().collect::<Vec<_>>())
            .fetch_all(conn)
            .await?;
    ensure!(
        rows.len() == wanted.len(),
        "missing directory index, rebuild required"
    );
    for (id, Json(dir)) in rows {
        ensure!(
            digest(&dir)? == id,
            "corrupt directory index, rebuild required"
        );
        nodes.insert(id, dir);
    }
    Ok(())
}

#[derive(Default)]
struct Edits<'a> {
    files: BTreeMap<&'a str, &'a Option<String>>,
    dirs: BTreeMap<&'a str, Edits<'a>>,
}

impl<'a> Edits<'a> {
    fn parse(patch: &'a Patch) -> Result<Self> {
        let mut root = Self::default();
        for (path, value) in patch {
            validate_path(path).map_err(anyhow::Error::msg)?;
            let mut edit = &mut root;
            let mut key = path.as_str();
            while let Some((head, tail)) = key.split_once('/') {
                edit = edit.dirs.entry(head).or_default();
                key = tail;
            }
            edit.files.insert(key, value);
        }
        Ok(root)
    }

    // Remove old files first, edit subdirectories next, then add new files.
    // This permits file <-> directory replacements only with explicit deletions.
    fn apply_to(
        &self,
        prefix: &str,
        id: &str,
        old: &Nodes,
        new: &mut Nodes,
        unchanged: &mut Vec<String>,
    ) -> Result<String> {
        let mut dir = old[id].clone();
        for (name, value) in &self.files {
            if value.is_none() {
                match dir.remove(*name) {
                    Some(Entry::Dir(_)) => bail!("path conflict: {prefix}{name} is a directory"),
                    Some(Entry::Blob(_)) => (),
                    None => unchanged.push(format!("{prefix}{name}")),
                }
            }
        }
        for (name, edit) in &self.dirs {
            let child = match dir.get(*name) {
                Some(Entry::Dir(id)) => id.as_str(),
                Some(Entry::Blob(_)) => bail!("path conflict: {prefix}{name} is a file"),
                None => "",
            };
            let hash = edit.apply_to(&format!("{prefix}{name}/"), child, old, new, unchanged)?;
            if hash.is_empty() {
                dir.remove(*name);
            } else {
                dir.insert(name.to_string(), Entry::Dir(hash));
            }
        }
        for (name, value) in &self.files {
            if let Some(hash) = value {
                ensure!(
                    !matches!(dir.get(*name), Some(Entry::Dir(_))),
                    "path conflict: {prefix}{name} is a directory"
                );
                if matches!(dir.get(*name), Some(Entry::Blob(old)) if hash == old) {
                    unchanged.push(format!("{prefix}{name}"));
                } else {
                    dir.insert(name.to_string(), Entry::Blob(hash.clone()));
                }
            }
        }
        if dir.is_empty() {
            return Ok(String::new());
        }
        let hash = digest(&dir)?;
        if !old.contains_key(&hash) {
            new.insert(hash.clone(), dir);
        }
        Ok(hash)
    }
}

/// Apply a patch to a root and return the new root. An empty root is "".
/// The caller checks that blob references belong to this repository.
pub async fn apply(
    conn: &mut PgConnection,
    repo: &str,
    root: &str,
    patch: &Patch,
) -> Result<String> {
    apply_inner(conn, repo, root, patch, &mut Vec::new()).await
}

/// Save and canonicalize an uploaded patch. Entries that delete a missing file
/// or repeat the old content are excluded from the persisted first-parent diff.
pub async fn apply_save(
    conn: &mut PgConnection,
    repo: &str,
    root: &str,
    patch: &mut Patch,
) -> Result<String> {
    let mut unchanged = Vec::new();
    let hash = apply_inner(conn, repo, root, patch, &mut unchanged).await?;
    for path in unchanged {
        patch.remove(&path);
    }
    Ok(hash)
}

async fn apply_inner(
    conn: &mut PgConnection,
    repo: &str,
    root: &str,
    patch: &Patch,
    unchanged: &mut Vec<String>,
) -> Result<String> {
    if patch.is_empty() {
        return Ok(root.to_string());
    }
    let edit = Edits::parse(patch)?;
    let mut old = Nodes::from([(String::new(), Directory::new())]);
    let mut level = vec![(root.to_string(), &edit)];
    while !level.is_empty() {
        load(conn, repo, level.iter().map(|(id, _)| id), &mut old).await?;
        let mut next = Vec::new();
        for (id, edits) in level {
            for (name, sub) in &edits.dirs {
                if let Some(Entry::Dir(child)) = old[&id].get(*name) {
                    next.push((child.clone(), sub));
                }
            }
        }
        level = next;
    }

    let mut new = Nodes::new();
    let root = edit.apply_to("", root, &old, &mut new, unchanged)?;
    persist(conn, repo, &new).await?;
    Ok(root)
}

async fn persist(conn: &mut PgConnection, repo: &str, new: &Nodes) -> Result<()> {
    // Stable hash order also keeps racing insertions in the same lock order.
    for batch in new.iter().collect::<Vec<_>>().chunks(512) {
        let mut query = QueryBuilder::new("INSERT INTO flow_trees (repo,hash,entries) ");
        query.push_values(batch, |mut row, (hash, dir)| {
            row.push_bind(repo).push_bind(*hash).push_bind(Json(*dir));
        });
        query
            .push(" ON CONFLICT DO NOTHING")
            .build()
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Graft previously persisted, disjoint subtrees onto a destination revision.
/// The caller must supply the complete canonical patch from common to from.
/// Any overlapping top-level entry requires ordinary three-way reconciliation.
pub async fn splice(
    conn: &mut PgConnection,
    repo: &str,
    common: &str,
    from: &str,
    to: &str,
    patch: &Patch,
) -> Result<Option<String>> {
    let mut nodes = Nodes::from([(String::new(), Directory::new())]);
    let ids = [common.to_owned(), from.to_owned(), to.to_owned()];
    load(conn, repo, ids.iter(), &mut nodes).await?;
    let base = &nodes[common];
    let source = &nodes[from];
    let target = &nodes[to];
    let affected: BTreeSet<_> = patch.keys().map(|p| p.split('/').next().unwrap()).collect();
    if affected
        .iter()
        .any(|name| target.get(*name) != base.get(*name))
    {
        return Ok(None);
    }
    // Be conservative if a caller omitted any changed top-level entry.
    if base
        .keys()
        .chain(source.keys())
        .any(|name| !affected.contains(name.as_str()) && base.get(name) != source.get(name))
    {
        return Ok(None);
    }
    let mut merged = target.clone();
    for name in affected {
        match source.get(name) {
            Some(child) => {
                merged.insert(name.into(), child.clone());
            }
            None => {
                merged.remove(name);
            }
        }
    }
    if merged.is_empty() {
        return Ok(Some(String::new()));
    }
    let id = digest(&merged)?;
    if !nodes.contains_key(&id) {
        persist(conn, repo, &Nodes::from([(id.clone(), merged)])).await?;
    }
    Ok(Some(id))
}

/// Fetch only the directories on one file's path in a single round trip.
/// Never descend into the final component, even if it names a directory.
pub async fn lookup(
    conn: &mut PgConnection,
    repo: &str,
    root: &str,
    path: &str,
) -> Result<Option<String>> {
    validate_path(path).map_err(anyhow::Error::msg)?;
    if root.is_empty() {
        return Ok(None);
    }
    let parts: Vec<_> = path.split('/').collect();
    // Look up the unique (repo, hash) at each level. Stale planner statistics
    // for a growing repository can otherwise scan every directory per step.
    let rows: Vec<(String, Json<Directory>)> = sqlx::query_as(
        "WITH RECURSIVE ancestors AS (
           SELECT 1 AS depth, hash, entries FROM flow_trees WHERE repo=$1 AND hash=$2
           UNION ALL
           SELECT a.depth+1, t.hash, t.entries FROM ancestors a
           CROSS JOIN LATERAL (
             SELECT hash, entries FROM flow_trees
             WHERE repo=$1 AND hash=(a.entries->($3::text[])[a.depth]->>'Dir')
             LIMIT 1
           ) t
           WHERE a.depth < cardinality($3::text[])
         ) SELECT hash, entries FROM ancestors ORDER BY depth",
    )
    .bind(repo)
    .bind(root)
    .bind(&parts)
    .fetch_all(conn)
    .await?;
    let mut expected = root.to_string();
    let mut rows = rows.into_iter();
    for (i, name) in parts.iter().enumerate() {
        let (id, Json(dir)) = rows
            .next()
            .context("missing directory index, rebuild required")?;
        ensure!(
            expected == id && digest(&dir)? == id,
            "corrupt directory index, rebuild required"
        );
        match dir.get(*name) {
            Some(Entry::Blob(hash)) if i + 1 == parts.len() => return Ok(Some(hash.clone())),
            Some(Entry::Dir(hash)) => expected.clone_from(hash),
            _ => return Ok(None),
        }
    }
    Ok(None)
}

/// List files at a revision. Each filter is a file or directory, never a
/// partial name. Unselected directories are skipped without loading them.
pub async fn tree(
    conn: &mut PgConnection,
    repo: &str,
    root: &str,
    paths: &[String],
) -> Result<Tree> {
    let mut nodes = Nodes::from([(String::new(), Directory::new())]);
    let mut level = vec![(String::new(), root.to_string(), paths.is_empty())];
    let mut selected = BTreeSet::new();
    let mut ancestors = BTreeSet::new();
    for path in paths {
        validate_path(path).map_err(anyhow::Error::msg)?;
        selected.insert(path.as_str());
        for (i, _) in path.match_indices('/') {
            ancestors.insert(&path[..i]);
        }
    }
    let mut result = Tree::new();
    while !level.is_empty() {
        load(conn, repo, level.iter().map(|(_, id, _)| id), &mut nodes).await?;
        let mut next = Vec::new();
        for (prefix, id, all) in level {
            for (name, entry) in &nodes[&id] {
                let path = format!("{prefix}{name}");
                let include = all || selected.contains(path.as_str());
                match entry {
                    Entry::Blob(hash) if include => {
                        result.insert(path, hash.clone());
                    }
                    Entry::Dir(hash) if include || ancestors.contains(path.as_str()) => {
                        next.push((format!("{path}/"), hash.clone(), include));
                    }
                    _ => {}
                }
            }
        }
        level = next;
    }
    Ok(result)
}

/// Produce the first-parent patch from one tree to another. Equal directory
/// hashes prune entire subtrees even when comparing distant revisions.
pub async fn diff(
    conn: &mut PgConnection,
    repo: &str,
    from_root: &str,
    to_root: &str,
) -> Result<Patch> {
    diff_inner(conn, repo, from_root, to_root, None).await
}

/// Restrict the other side of a merge to changes that can collide with the
/// incoming patch. Include both ancestors and descendants to detect a file in
/// one workspace replacing a directory changed by the other.
pub async fn intersecting_diff(
    conn: &mut PgConnection,
    repo: &str,
    from_root: &str,
    to_root: &str,
    incoming: &Patch,
) -> Result<Patch> {
    diff_inner(conn, repo, from_root, to_root, Some(incoming)).await
}

async fn diff_inner(
    conn: &mut PgConnection,
    repo: &str,
    from_root: &str,
    to_root: &str,
    filter: Option<&Patch>,
) -> Result<Patch> {
    let mut patch = Patch::new();
    if from_root == to_root || filter.is_some_and(Patch::is_empty) {
        return Ok(patch);
    }
    let mut ancestors = BTreeSet::new();
    if let Some(paths) = filter {
        for path in paths.keys() {
            for (i, _) in path.match_indices('/') {
                ancestors.insert(&path[..i]);
            }
        }
    }
    let mut nodes = Nodes::from([(String::new(), Directory::new())]);
    let mut level = vec![(
        String::new(),
        from_root.to_string(),
        to_root.to_string(),
        filter.is_none(),
    )];
    while !level.is_empty() {
        load(
            conn,
            repo,
            level.iter().flat_map(|(_, a, b, _)| [a, b]),
            &mut nodes,
        )
        .await?;
        let mut next = Vec::new();
        for (prefix, a, b, all) in level {
            let before = nodes.get(&a).context("missing old directory")?;
            let after = nodes.get(&b).context("missing new directory")?;
            for name in before
                .keys()
                .chain(after.keys().filter(|name| !before.contains_key(*name)))
            {
                let (old, new) = (before.get(name), after.get(name));
                if old == new {
                    continue;
                }
                let path = format!("{prefix}{name}");
                let include = all || filter.is_some_and(|paths| paths.contains_key(&path));
                if !include && !ancestors.contains(path.as_str()) {
                    continue;
                }
                if let Some(Entry::Blob(hash)) = new {
                    patch.insert(path.clone(), Some(hash.clone()));
                } else if matches!(old, Some(Entry::Blob(_))) {
                    patch.insert(path.clone(), None);
                }
                match (old, new) {
                    (Some(Entry::Dir(left)), Some(Entry::Dir(right))) => {
                        next.push((format!("{path}/"), left.clone(), right.clone(), include))
                    }
                    (Some(Entry::Dir(left)), _) => {
                        next.push((format!("{path}/"), left.clone(), String::new(), include))
                    }
                    (_, Some(Entry::Dir(right))) => {
                        next.push((format!("{path}/"), String::new(), right.clone(), include))
                    }
                    _ => {}
                }
            }
        }
        level = next;
    }
    Ok(patch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flow_core::MAX_PATH_DEPTH;
    use sqlx::Connection;

    fn patch(items: &[(&str, Option<&str>)]) -> Patch {
        items
            .iter()
            .map(|(path, value)| (path.to_string(), value.map(String::from)))
            .collect()
    }

    #[test]
    fn patches_are_bounded_and_cannot_hide_a_file() -> Result<()> {
        let old = Nodes::from([(String::new(), Directory::new())]);
        let mut new = Nodes::new();
        let long = vec!["a"; MAX_PATH_DEPTH].join("/");
        let first = patch(&[(&long, Some("hash"))]);
        Edits::parse(&first)?.apply_to("", "", &old, &mut new, &mut Vec::new())?;
        assert_eq!(new.len(), MAX_PATH_DEPTH);
        assert!(Edits::parse(&patch(&[(&format!("{long}/a"), Some("hash"))])).is_err());
        let invalid = patch(&[("a", Some("1")), ("a/b", Some("2"))]);
        assert!(Edits::parse(&invalid)?
            .apply_to("", "", &old, &mut new, &mut Vec::new())
            .is_err());
        Ok(())
    }

    async fn test_db() -> Result<Option<PgConnection>> {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("Set DATABASE_URL to run the PostgreSQL tree integration test");
            return Ok(None);
        };
        // Session-local test using the real migration with a temporary table.
        let mut c = PgConnection::connect(&url).await?;
        let sql = include_str!("../../../migrations/0002_storage.sql")
            .replace("CREATE TABLE", "CREATE TEMP TABLE");
        sqlx::query(&sql).execute(&mut c).await?;
        Ok(Some(c))
    }

    #[tokio::test]
    async fn splice_disjoint_roots_and_drop_noops() -> Result<()> {
        let Some(mut c) = test_db().await? else {
            return Ok(());
        };
        let initial = patch(&[("a/f", Some("1")), ("b", Some("2")), ("gone", Some("3"))]);
        let common = apply(&mut c, "repo", "", &initial).await?;
        let target = apply(&mut c, "repo", &common, &patch(&[("b", Some("4"))])).await?;
        let mut patch1 = patch(&[
            ("b", Some("2")),
            ("absent", None),
            ("a/f", Some("1")),
            ("a/no", None),
            ("a/new", Some("content")),
            ("gone", None),
            ("tree/nested/path", Some("new")),
        ]);
        let from = apply_save(&mut c, "repo", &common, &mut patch1).await?;
        assert_eq!(patch1, diff(&mut c, "repo", &common, &from).await?);
        let result = splice(&mut c, "repo", &common, &from, &target, &patch1)
            .await?
            .unwrap();
        assert_eq!(diff(&mut c, "repo", &target, &result).await?, patch1);
        assert_eq!(apply(&mut c, "repo", &target, &patch1).await?, result);
        let other = apply(
            &mut c,
            "repo",
            &common,
            &patch(&[("a/other", Some("another"))]),
        )
        .await?;
        assert!(splice(&mut c, "repo", &common, &from, &other, &patch1)
            .await?
            .is_none());
        assert!(
            splice(&mut c, "repo", &common, &from, &target, &Patch::new())
                .await?
                .is_none()
        );
        let mut repeated = patch1.clone();
        assert_eq!(
            apply_save(&mut c, "repo", &from, &mut repeated).await?,
            from
        );
        assert!(repeated.is_empty());
        let clear = diff(&mut c, "repo", &common, "").await?;
        assert_eq!(
            splice(&mut c, "repo", &common, "", &common, &clear).await?,
            Some(String::new())
        );
        Ok(())
    }

    #[tokio::test]
    async fn postgres_history_sparse_reads_and_rebuild() -> Result<()> {
        let Some(mut c) = test_db().await? else {
            return Ok(());
        };
        let initial = patch(&[
            ("a", Some("x")),
            ("aa/日本語/file", Some("y")),
            ("b/c", Some("z")),
            ("d/c", Some("z")),
        ]);
        let first = apply(&mut c, "repo", "", &initial).await?;
        assert_eq!(
            lookup(&mut c, "repo", &first, "aa/日本語/file").await?,
            Some("y".into())
        );
        for missing in ["aa/日本語", "a/x", "not-found", "b/e"] {
            assert_eq!(lookup(&mut c, "repo", &first, missing).await?, None);
        }
        assert_eq!(diff(&mut c, "repo", "", &first).await?, initial);
        assert_eq!(tree(&mut c, "repo", &first, &[]).await?.len(), 4);
        assert!(tree(&mut c, "other", &first, &[]).await.is_err());
        assert_eq!(
            tree(
                &mut c,
                "repo",
                &first,
                &["a".into(), "b".into(), "d/c".into()]
            )
            .await?,
            Tree::from([
                ("a".into(), "x".into()),
                ("b/c".into(), "z".into()),
                ("d/c".into(), "z".into())
            ])
        );
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM flow_trees")
            .fetch_one(&mut c)
            .await?;
        assert_eq!(count, 4); // b and d share the same child directory.
        for bad in ["a/b", "aa", "aa/日本語"] {
            assert!(apply(&mut c, "repo", &first, &patch(&[(bad, Some("x"))]))
                .await
                .is_err());
        }
        let changes = patch(&[
            ("a", None),
            ("a/new", Some("new")),
            ("aa/日本語/file", None),
            ("aa", Some("flat")),
            ("d/c", Some("edit")),
        ]);
        let second = apply(&mut c, "repo", &first, &changes).await?;
        // Compare the pruned traversal to a full diff filtered independently,
        // including both directions of a file/directory replacement.
        for (from, to) in [("", &first), (&first[..], &second), (&second[..], &first)] {
            let full = diff(&mut c, "repo", from, to).await?;
            for filter in [
                Patch::new(),
                patch(&[("a", Some("else")), ("d", None)]),
                patch(&[("aa/other", Some("descendant"))]),
                patch(&[("aa/日本語/file", None)]),
                patch(&[("aa", None), ("aa/sub", Some("new"))]),
                patch(&[("missing", Some("unused"))]),
                full.clone(),
            ] {
                let mut expected = full.clone();
                expected.retain(|path, _| {
                    filter.keys().any(|key| {
                        path == key
                            || path.starts_with(&format!("{key}/"))
                            || key.starts_with(&format!("{path}/"))
                    })
                });
                assert_eq!(
                    intersecting_diff(&mut c, "repo", from, to, &filter).await?,
                    expected
                );
            }
        }
        // A broken index for b/c (shared with d/c) affects a full listing.
        // Looking up a and comparing an edit of a skip both subtrees.
        let only_a = patch(&[("a", Some("x2"))]);
        let alternate = apply(&mut c, "repo", &first, &only_a).await?;
        let mut tx = c.begin().await?;
        sqlx::query(
            "UPDATE flow_trees SET entries='{}'
            WHERE hash=(SELECT entries->'b'->>'Dir' FROM flow_trees WHERE hash=$1)",
        )
        .bind(&first)
        .execute(&mut *tx)
        .await?;
        assert!(tree(&mut tx, "repo", &first, &[]).await.is_err());
        assert!(lookup(&mut tx, "repo", &first, "b/c").await.is_err());
        assert_eq!(lookup(&mut tx, "repo", &first, "b").await?, None);
        assert_eq!(
            tree(&mut tx, "repo", &first, &["a".into()]).await?,
            Tree::from([("a".into(), "x".into())])
        );
        assert_eq!(diff(&mut tx, "repo", &first, &alternate).await?, only_a);
        let doomed = apply(&mut tx, "repo", &second, &patch(&[("e/d", Some("new"))])).await?;
        tx.rollback().await?;
        assert!(tree(&mut c, "repo", &doomed, &[]).await.is_err());

        assert_eq!(diff(&mut c, "repo", &first, &second).await?, changes);
        assert_eq!(diff(&mut c, "repo", "", &first).await?, initial);
        let undo = diff(&mut c, "repo", &second, &first).await?;
        assert_eq!(apply(&mut c, "repo", &second, &undo).await?, first);
        let clear = diff(&mut c, "repo", &first, "").await?;
        assert_eq!(apply(&mut c, "repo", &first, &clear).await?, "");

        sqlx::query("DELETE FROM flow_trees WHERE hash=$1")
            .bind(&second)
            .execute(&mut c)
            .await?;
        assert!(tree(&mut c, "repo", &second, &[]).await.is_err());
        assert_eq!(apply(&mut c, "repo", &first, &changes).await?, second);
        assert_eq!(diff(&mut c, "repo", &first, &second).await?, changes);
        Ok(())
    }
}
