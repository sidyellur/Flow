//! Apply a complete set of monitor notifications to a verified baseline.
//! The caller holds the Store lock, has checked the monitor generation and
//! retains earlier unsaved paths. A missing answer means run a normal scan.
//! Never use this shortcut to authorize a checkout or an overwrite.
use crate::working;
use anyhow::Result;
use flow_local::{Entry, Store, Tree, SYMLINK};
use std::{collections::BTreeSet, fs, io::ErrorKind};

const MAX_PATHS: usize = 128;
const IGNORE: &str = ".flowignore";

/// Only real changes, sorted by path. A deletion has no new entry.
pub type Changes = Vec<(String, Option<Entry>)>;

pub fn changes(
    store: &Store,
    tracked: &Tree,
    paths: &[String],
    save: bool,
) -> Result<Option<Changes>> {
    // Even an unchanged symlink can traverse a newly created symlink.
    // The full scanner validates the entire resulting graph together.
    if paths.len() > MAX_PATHS
        || paths.iter().any(|p| p == IGNORE)
        || tracked.values().any(|entry| entry.mode == SYMLINK)
    {
        return Ok(None);
    }

    // A changed ignore file may expose paths with no individual events.
    let Ok(contents) = working::read_ignore(&store.root) else {
        return Ok(None);
    };
    match (contents.as_deref(), tracked.get(IGNORE)) {
        (None, None) => {}
        (Some(bytes), Some(old)) if blake3::hash(bytes).to_hex().as_str() == old.hash => {}
        _ => return Ok(None),
    }
    let rules = working::ignore_rules(contents.as_deref())?;
    let sparse = working::sparse(store)?;
    let mut scanner = working::Scanner::new(tracked, save.then_some(store));
    let mut delta = Vec::new();
    let mut pending = 0;
    #[cfg(unix)]
    let root = fs::symlink_metadata(&store.root)?;
    for path in paths.iter().collect::<BTreeSet<_>>() {
        // Outside events may be ignored, or a new file that must block a
        // sparse save. Let the full scan apply the same rules as checkout.
        if !working::selected(path, &sparse) {
            return Ok(None);
        }
        // Validate all components and inspect each ancestor without following
        // links. A missing ancestor is a structural change, not a leaf delete.
        let Ok(file) = working::checked_path(&store.root, path) else {
            return Ok(None);
        };
        let before = tracked.get(path);
        if before.is_none() && working::tracked_below(path, tracked) {
            return Ok(None);
        }
        let mut start = 0;
        for name in path.split('/') {
            let end = start + name.len();
            let prefix = &path[..end];
            if working::ignored(prefix, name, &rules)
                || (end < path.len() && tracked.contains_key(prefix))
            {
                return Ok(None);
            }
            start = end + 1;
        }

        let after = match fs::symlink_metadata(&file) {
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
            Ok(metadata) => {
                if !metadata.is_file() {
                    return Ok(None);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if metadata.dev() != root.dev() || metadata.nlink() != 1 {
                        return Ok(None);
                    }
                }
                // Keep save data in the shared pending batch until every
                // path passes preflight. Large batches take the normal path.
                pending = metadata.len().saturating_add(pending);
                if save && pending > working::BATCH_BYTES as u64 {
                    return Ok(None);
                }
                Some(scanner.entry(path, &file, &metadata)?)
            }
        };
        if before != after.as_ref() {
            delta.push((path.clone(), after));
        }
    }
    // All accepted entries are regular files, so the link graph is empty.
    scanner.finish(&store.root, tracked)?;
    Ok(Some(delta))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{tempdir, TempDir};

    fn project() -> Result<(TempDir, Store, Tree)> {
        let dir = tempdir()?;
        let store = Store::init(dir.path())?;
        fs::create_dir(dir.path().join("src"))?;
        for name in ["src/main", "src/remove", "same", "mode"] {
            fs::write(dir.path().join(name), name)?;
        }
        let tracked = working::scan(&store, &Tree::new(), true)?;
        Ok((dir, store, tracked))
    }

    fn fallback(store: &Store, tracked: &Tree, path: &str) -> Result<()> {
        for save in [false, true] {
            assert!(
                changes(store, tracked, &[path.into()], save)?.is_none(),
                "{path}"
            );
        }
        Ok(())
    }

    #[test]
    fn sorted_delta_matches_full_scan_and_only_save_writes_objects() -> Result<()> {
        let (dir, store, mut tracked) = project()?;
        assert_eq!(changes(&store, &tracked, &[], false)?, Some(Vec::new()));
        fs::rename(dir.path().join("src/remove"), dir.path().join("moved"))?;
        fs::write(dir.path().join("src/main"), b"changed\0\xff")?;
        fs::write(dir.path().join("src/ü"), vec![0xfe; 65_537])?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path().join("mode"), fs::Permissions::from_mode(0o755))?;
        }
        let events = [
            "src/ü",
            "src/remove",
            "src/main",
            "same",
            "temporary",
            "mode",
            "moved",
            "src/main",
        ]
        .map(String::from);
        let expected = working::scan(&store, &tracked, false)?;
        let before = store.objects("blobs")?;
        let inspected = changes(&store, &tracked, &events, false)?.unwrap();
        assert_eq!(store.objects("blobs")?, before);
        let saved = changes(&store, &tracked, &events, true)?.unwrap();
        assert_eq!(saved, inspected);
        assert!(saved.windows(2).all(|p| p[0].0 < p[1].0));
        assert!(saved
            .iter()
            .all(|(path, entry)| tracked.get(path) != entry.as_ref()));
        for (path, entry) in saved {
            if let Some(entry) = entry {
                assert_eq!(store.blob(&entry.hash)?, fs::read(dir.path().join(&path))?);
                tracked.insert(path, entry);
            } else {
                tracked.remove(&path);
            }
        }
        assert_eq!(tracked, expected);
        assert_eq!(changes(&store, &tracked, &events, true)?, Some(Vec::new()));
        Ok(())
    }

    #[test]
    fn invalid_paths_links_and_tree_replacements_never_publish_partial_batches() -> Result<()> {
        let (dir, store, tracked) = project()?;
        for path in [
            "",
            ".",
            "..",
            "src/../same",
            ".FLOW/HEAD",
            ".git/config",
            "src//main",
            "absent/child",
            "src",
            "same/child",
            "/etc/passwd",
        ] {
            fallback(&store, &tracked, path)?;
        }
        let before = store.objects("blobs")?;
        fs::write(dir.path().join("added"), "new object")?;
        assert!(changes(&store, &tracked, &["added".into(), "src".into()], true)?.is_none());
        assert_eq!(store.objects("blobs")?, before);
        fs::rename(dir.path().join("src"), dir.path().join("new-dir"))?;
        fs::write(dir.path().join("src"), "replacement")?;
        fallback(&store, &tracked, "src")?;
        fallback(&store, &tracked, "src/main")?;
        fs::remove_file(dir.path().join("same"))?;
        fs::create_dir(dir.path().join("same"))?;
        fs::write(dir.path().join("same/child"), "child")?;
        fallback(&store, &tracked, "same/child")?;
        let paths = vec!["added".to_string(); MAX_PATHS + 1];
        assert!(changes(&store, &tracked, &paths, true)?.is_none());
        fs::File::create(dir.path().join("large"))?.set_len(working::BATCH_BYTES as u64 + 1)?;
        assert!(changes(&store, &tracked, &["large".to_string()], true)?.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn links_or_link_ancestors_require_full_graph_validation() -> Result<()> {
        let (dir, store, tracked) = project()?;
        let outside = tempdir()?;
        fs::write(outside.path().join("secret"), "outside")?;
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(outside.path(), &link)?;
        fallback(&store, &tracked, "link/secret")?;
        fallback(&store, &tracked, "link")?;
        fs::remove_file(&link)?;
        std::os::unix::fs::symlink("same", &link)?;
        let linked = working::scan(&store, &tracked, true)?;
        fallback(&store, &linked, "same")?;
        fs::hard_link(dir.path().join("same"), outside.path().join("alias"))?;
        fallback(&store, &tracked, "same")?;
        Ok(())
    }

    #[test]
    fn ignored_components_and_ignore_changes_require_full_scan() -> Result<()> {
        let (dir, store, tracked) = project()?;
        fs::write(dir.path().join(IGNORE), "src/\nlocal\n")?;
        fallback(&store, &tracked, IGNORE)?;
        fallback(&store, &tracked, "same")?;
        let tracked = working::scan(&store, &tracked, true)?;
        for path in ["src/main", "src/new", ".env", ".env.local", "local", IGNORE] {
            fallback(&store, &tracked, path)?;
        }
        fs::write(dir.path().join(".env.example"), "public")?;
        assert_eq!(
            changes(&store, &tracked, &[".env.example".into()], false)?
                .unwrap()
                .len(),
            1
        );
        fs::write(dir.path().join(IGNORE), "different/")?;
        fallback(&store, &tracked, "same")?;
        fs::remove_file(dir.path().join(IGNORE))?;
        fallback(&store, &tracked, "same")?;
        Ok(())
    }
}
