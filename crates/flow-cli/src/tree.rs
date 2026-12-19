//! Adapt legacy server manifests to the same working tree as local checkouts.
//! The persisted manifest covers only paths in the sparse view.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{ensure, Context, Result};
use flow_core::MAX_BLOB_BYTES;
use flow_local::{Entry, Tree};
use tempfile::TempDir;

use crate::working::{self, selected};

pub type Manifest = BTreeMap<String, String>;

pub fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub fn entry(id: &str) -> Result<Entry> {
    Entry::decode(id).map_err(anyhow::Error::msg)
}

fn decode(manifest: &Manifest) -> Result<Tree> {
    manifest
        .iter()
        .map(|(path, id)| {
            Ok((
                path.clone(),
                entry(id).with_context(|| format!("invalid entry at {path}"))?,
            ))
        })
        .collect()
}

pub fn scan(root: &Path, sparse: &[String], tracked: &Manifest) -> Result<Manifest> {
    Ok(working::verify(root, &decode(tracked)?, sparse)?
        .into_iter()
        .map(|(path, entry)| (path, entry.encode()))
        .collect())
}

pub fn changed<'a>(old: &'a Manifest, new: &'a Manifest) -> BTreeSet<&'a str> {
    old.keys()
        .chain(new.keys())
        .filter(|p| old.get(*p) != new.get(*p))
        .map(String::as_str)
        .collect()
}

/// Check the current sparse view both before and after fetching the target.
/// The old view may have a local .flowignore that must be preserved.
pub fn checkout(
    root: &Path,
    old_sparse: &[String],
    new_sparse: &[String],
    old: &Manifest,
    new: &Manifest,
    mut fetch: impl FnMut(&str, &str) -> Result<Vec<u8>>,
) -> Result<()> {
    let old = decode(old)?;
    working::clean(root, &old, old_sparse)?;
    let new = decode(new)?;
    for path in new.keys() {
        ensure!(
            selected(path, new_sparse),
            "unexpected path outside sparse selection: {path}"
        );
    }
    let dir = TempDir::with_prefix_in("recovery-", root.join(".flow"))?;
    let mut swapping = false;
    let result = working::replace(
        root,
        &old,
        &new,
        dir.path(),
        old_sparse,
        |path, hash| {
            let bytes = fetch(path, hash)?;
            ensure!(
                bytes.len() <= MAX_BLOB_BYTES && digest(&bytes) == hash,
                "content mismatch for {path}. Retry or contact the server operator."
            );
            Ok(bytes)
        },
        || {
            swapping = true;
            Ok(())
        },
    );
    if swapping && result.is_err() {
        let backup = dir.keep().join("backup");
        return result.with_context(|| {
            format!(
                "checkout incomplete. Inspect saved files at {}",
                backup.display()
            )
        });
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn sample() -> (TempDir, Manifest) {
        let dir = tempdir().unwrap();
        fs::create_dir(dir.path().join(".flow")).unwrap();
        fs::write(dir.path().join("a"), b"original").unwrap();
        let old = scan(dir.path(), &[], &Manifest::new()).unwrap();
        (dir, old)
    }

    #[test]
    fn oversized_build_output_stops_the_scan_until_ignored() {
        let (dir, old) = sample();
        fs::File::create(dir.path().join("build.bin"))
            .unwrap()
            .set_len(MAX_BLOB_BYTES as u64 + 1)
            .unwrap();
        let err = scan(dir.path(), &[], &old).unwrap_err();
        assert!(err.to_string().contains("build.bin exceeds 128 MiB"));
        fs::write(dir.path().join(".flowignore"), "build.bin\n").unwrap();
        let files = scan(dir.path(), &[], &old).unwrap();
        assert_eq!(files["a"], old["a"]);
        assert!(!files.contains_key("build.bin"));
    }

    #[test]
    fn failed_fetch_keeps_original_files() {
        let (dir, old) = sample();
        let new = Manifest::from([("a".into(), digest(b"next")), ("b".into(), digest(b"oops"))]);
        let result = checkout(
            dir.path(),
            &[],
            &[],
            &old,
            &new,
            |_, _| Ok(b"next".to_vec()),
        );
        assert!(result.is_err());
        assert_eq!(scan(dir.path(), &[], &Manifest::new()).unwrap(), old);
    }

    #[test]
    fn concurrent_edit_during_download_cannot_be_overwritten() {
        let (dir, old) = sample();
        let new = Manifest::from([("a".into(), digest(b"next"))]);
        let result = checkout(dir.path(), &[], &[], &old, &new, |_, _| {
            fs::write(dir.path().join("a"), "edit")?;
            Ok(b"next".to_vec())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"edit");
    }

    #[test]
    fn switching_sparse_selection_replaces_only_clean_working_files() {
        let (dir, old) = sample();
        let new = Manifest::from([("src/sub".into(), digest(b"new"))]);
        let paths = ["src".into()];
        assert!(!selected("src2/sub", &paths));
        checkout(dir.path(), &[], &paths, &old, &new, |_, _| {
            Ok(b"new".to_vec())
        })
        .unwrap();
        assert_eq!(scan(dir.path(), &[], &Manifest::new()).unwrap(), new);
        fs::write(dir.path().join("outside"), "new").unwrap();
        assert!(scan(dir.path(), &paths, &new).is_err());
    }

    #[test]
    fn switching_views_checks_current_selection_and_protects_local_ignore_file() {
        let (dir, old) = sample();
        let root = dir.path();
        let local = root.join(".flowignore");
        fs::write(&local, b"build/\n").unwrap();
        let sparse = ["a".into()];
        let mut next = Manifest::from([("src/b".into(), digest(b"new"))]);
        next.insert(".flowignore".into(), digest(b"new"));
        let err =
            checkout(root, &sparse, &[], &old, &next, |_, _| Ok(b"new".to_vec())).unwrap_err();
        assert!(err.to_string().contains("move ignored file"));
        assert_eq!(fs::read(root.join("a")).unwrap(), b"original");
        assert_eq!(fs::read(&local).unwrap(), b"build/\n");

        next.remove(".flowignore");
        checkout(root, &sparse, &["src".into()], &old, &next, |_, _| {
            Ok(b"new".to_vec())
        })
        .unwrap();
        assert_eq!(fs::read(root.join("src/b")).unwrap(), b"new");
        assert_eq!(fs::read(&local).unwrap(), b"build/\n");
    }

    #[test]
    fn invalid_modes_and_sparse_prefix_confusion_fail_before_fetching() {
        let (dir, old) = sample();
        for (path, value) in [
            ("src2/file", digest(b"no")),
            ("src/file", format!("100777:{}", digest(b"no"))),
            ("src/file", "120000:bad".to_owned()),
        ] {
            let new = Manifest::from([(path.into(), value)]);
            let result = checkout(dir.path(), &[], &["src".into()], &old, &new, |_, _| {
                panic!("unexpected fetch")
            });
            assert!(result.is_err());
            assert_eq!(scan(dir.path(), &[], &old).unwrap(), old);
        }
    }

    #[test]
    #[cfg(unix)]
    fn server_links_must_not_traverse_ignored_symlinks() {
        let (dir, old) = sample();
        let external = tempdir().unwrap();
        std::os::unix::fs::symlink(external.path(), dir.path().join(".env")).unwrap();
        let bytes = b".env/secret";
        let new = Manifest::from([("alias".into(), format!("120000:{}", digest(bytes)))]);
        let result = checkout(dir.path(), &[], &[], &old, &new, |_, id| {
            assert_eq!(id, digest(bytes));
            Ok(bytes.to_vec())
        });
        assert!(result.unwrap_err().to_string().contains("local symlink"));
        assert_eq!(scan(dir.path(), &[], &old).unwrap(), old);
        assert!(!dir.path().join("alias").is_symlink());
    }

    #[test]
    fn unsafe_remote_paths_fail_before_writing() {
        let (dir, old) = sample();
        for name in [
            "../escape",
            "/escape",
            "a/../b",
            ".flow/state.json",
            ".git/config",
        ] {
            let mut new = old.clone();
            new.insert(name.into(), digest(b"bad"));
            assert!(checkout(dir.path(), &[], &[], &old, &new, |_, _| panic!(
                "unexpected fetch"
            ))
            .is_err());
            assert_eq!(scan(dir.path(), &[], &Manifest::new()).unwrap(), old);
        }
    }

    #[test]
    fn ignores_only_new_files_and_preserves_tracked_descendants() {
        let (dir, mut old) = sample();
        fs::create_dir(dir.path().join("target")).unwrap();
        fs::create_dir(dir.path().join(".git")).unwrap();
        for path in [
            "target/keep",
            "target/skip",
            "target2",
            ".env",
            ".env.testing",
            ".env.example",
            ".git/config",
        ] {
            fs::write(dir.path().join(path), "contents").unwrap();
        }
        old.insert("target/keep".into(), digest(b"previous"));
        fs::write(dir.path().join(".flowignore"), "# test\ntarget/\na\n").unwrap();
        let files = scan(dir.path(), &[], &old).unwrap();
        assert_eq!(
            files.keys().map(String::as_str).collect::<Vec<_>>(),
            [".env.example", ".flowignore", "a", "target/keep", "target2"]
        );
    }

    #[test]
    fn ignored_local_files_are_never_replaced() {
        let (dir, old) = sample();
        fs::write(dir.path().join(".env"), b"private").unwrap();
        let new = Manifest::from([(".env".into(), digest(b"remote"))]);
        assert!(checkout(dir.path(), &[], &[], &old, &new, |_, _| Ok(
            b"remote".to_vec()
        ))
        .is_err());
        assert_eq!(fs::read(dir.path().join(".env")).unwrap(), b"private");
        assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"original");
    }

    #[test]
    fn ignored_child_prevents_directory_replacement_without_partial_edits() {
        let (dir, _) = sample();
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/tracked"), b"original").unwrap();
        fs::write(dir.path().join("src/.env"), b"private").unwrap();
        let old = scan(dir.path(), &[], &Manifest::new()).unwrap();
        let new = Manifest::from([("src".into(), digest(b"remote"))]);
        assert!(checkout(dir.path(), &[], &[], &old, &new, |_, _| Ok(
            b"remote".to_vec()
        ))
        .is_err());
        assert_eq!(scan(dir.path(), &[], &old).unwrap(), old);
        assert_eq!(fs::read(dir.path().join("src/.env")).unwrap(), b"private");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn supports_case_sensitive_paths() {
        let (dir, old) = sample();
        let mut new = old.clone();
        new.insert("A".into(), digest(b"next"));
        checkout(
            dir.path(),
            &[],
            &[],
            &old,
            &new,
            |_, _| Ok(b"next".to_vec()),
        )
        .unwrap();
        assert_eq!(scan(dir.path(), &[], &new).unwrap(), new);
    }

    #[test]
    #[cfg(unix)]
    fn symlinks_cannot_redirect_a_checkout() {
        let (dir, old) = sample();
        let external = tempdir().unwrap();
        std::os::unix::fs::symlink(external.path(), dir.path().join("linked")).unwrap();
        let new = Manifest::from([("linked/escaped".into(), digest(b"bad"))]);
        assert!(checkout(dir.path(), &[], &[], &old, &new, |_, _| panic!()).is_err());
        assert!(!external.path().join("escaped").exists());
        fs::write(dir.path().join(".flowignore"), "linked/").unwrap();
        let old = scan(dir.path(), &[], &old).unwrap();
        assert!(checkout(dir.path(), &[], &[], &old, &new, |_, _| Ok(b"bad".to_vec())).is_err());
        assert!(!external.path().join("escaped").exists());
    }
}
