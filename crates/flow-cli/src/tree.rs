//! Local materialization. The persisted manifest covers only paths in the sparse view.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    path::Path,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use flow_core::{validate_path, MAX_BLOB_BYTES};
use tempfile::TempDir;

pub type Manifest = BTreeMap<String, String>;

pub fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

// Hash directly from the file. A large build product in a working tree
// must not require an equally large allocation just to run status.
fn file_digest(file: &Path, path: &str) -> Result<String> {
    let mut hash = blake3::Hasher::new();
    let size_limit = MAX_BLOB_BYTES as u64;
    let file = fs::File::open(file).with_context(|| format!("opening {path}"))?;
    let advice = || {
        format!(
        "{path} exceeds 128 MiB. Move it outside the checkout or add it to .flowignore if untracked."
    )
    };
    ensure!(file.metadata()?.len() <= size_limit, advice());
    hash.update_reader(file.take(size_limit + 1))?;
    ensure!(hash.count() <= size_limit, advice());
    Ok(hash.finalize().to_hex().to_string())
}

pub fn selected(path: &str, sparse: &[String]) -> bool {
    sparse.is_empty()
        || sparse.iter().any(|prefix| {
            path == prefix
                || path
                    .strip_prefix(prefix)
                    .is_some_and(|tail| tail.starts_with('/'))
        })
}

fn rules(root: &Path) -> Result<Vec<String>> {
    let source = root.join(".flowignore");
    ensure!(!source.is_symlink(), ".flowignore cannot be a symlink");
    if !source.try_exists()? {
        return Ok(Vec::new());
    }
    ensure!(source.is_file(), ".flowignore must be a regular file");
    let mut rules = Vec::new();
    for line in fs::read_to_string(source)?.lines() {
        let rule = line.trim().strip_suffix('/').unwrap_or(line.trim());
        if rule.is_empty() || rule.starts_with('#') || rule == ".git" {
            continue;
        }
        validate_path(rule)
            .map_err(anyhow::Error::msg)
            .context("invalid .flowignore rule. Use literal root-relative paths")?;
        rules.push(rule.to_owned());
    }
    Ok(rules)
}

fn tracked_below(path: &str, tracked: &Manifest) -> bool {
    let prefix = format!("{path}/");
    tracked
        .range(prefix.clone()..)
        .next()
        .is_some_and(|(key, _)| key.starts_with(&prefix))
}

fn visit(
    dir: &Path,
    prefix: &str,
    sparse: &[String],
    files: &mut Manifest,
    tracked: &Manifest,
    rules: &[String],
    ignored_parent: bool,
) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow!("non-UTF-8 filename"))?;
        if (prefix.is_empty() && name == ".flow") || name.eq_ignore_ascii_case(".git") {
            continue;
        }
        let path = format!("{prefix}{name}");
        let ignored = if path == ".flowignore" {
            !selected(&path, sparse)
        } else {
            ignored_parent
                || name == ".env"
                || (name.starts_with(".env.") && name != ".env.example")
                || rules.iter().any(|rule| rule == &path)
        };
        // New ignore rules must never appear to delete existing files.
        if ignored && !tracked.contains_key(&path) && !tracked_below(&path, tracked) {
            continue;
        }
        validate_path(&path).map_err(anyhow::Error::msg)?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            visit(
                &entry.path(),
                &format!("{path}/"),
                sparse,
                files,
                tracked,
                rules,
                ignored,
            )?;
        } else {
            ensure!(
                kind.is_file(),
                "unsupported special file or link at {path}. Move it outside the workspace."
            );
            ensure!(
                selected(&path, sparse),
                "{path} is outside your sparse selection. Move it before continuing."
            );
            let id = file_digest(&entry.path(), &path)?;
            files.insert(path, id);
        }
    }
    Ok(())
}

pub fn scan(root: &Path, sparse: &[String], tracked: &Manifest) -> Result<Manifest> {
    let mut files = Manifest::new();
    visit(root, "", sparse, &mut files, tracked, &rules(root)?, false)?;
    Ok(files)
}

pub fn changed<'a>(old: &'a Manifest, new: &'a Manifest) -> BTreeSet<&'a str> {
    old.keys()
        .chain(new.keys())
        .filter(|p| old.get(*p) != new.get(*p))
        .map(String::as_str)
        .collect()
}

pub fn require_clean(root: &Path, old: &Manifest, sparse: &[String]) -> Result<()> {
    if let Some(path) = changed(old, &scan(root, sparse, old)?).first() {
        bail!("local edits at {path}. Save or move them before continuing.");
    }
    Ok(())
}

/// A tracked directory can become a file only when moving all of its
/// tracked children out of the way will leave nothing else behind.
fn check_directory(root: &Path, dir: &Path, old: &Manifest) -> Result<()> {
    ensure!(
        tracked_below(
            dir.to_str().context("cannot replace non-UTF-8 directory")?,
            old
        ),
        "move local directory {} before checking out a file there",
        dir.display()
    );
    for entry in fs::read_dir(root.join(dir))? {
        let entry = entry?;
        let path = dir.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            check_directory(root, &path, old)?;
        } else {
            ensure!(
                path.to_str().is_some_and(|p| old.contains_key(p)),
                "move ignored file {} before checking out a file at {}",
                path.display(),
                dir.display()
            );
        }
    }
    Ok(())
}

/// Recheck the current sparse view before and after downloading the target
/// view. A root .flowignore can be local to the current checkout.
/// Build the replacement before moving any files. Keep the originals if the
/// final swaps fail (for example due to disk exhaustion or concurrent edits).
pub fn checkout(
    root: &Path,
    old_sparse: &[String],
    new_sparse: &[String],
    old: &Manifest,
    new: &Manifest,
    mut fetch: impl FnMut(&str, &str) -> Result<Vec<u8>>,
) -> Result<()> {
    require_clean(root, old, old_sparse)?;

    for path in new.keys() {
        validate_path(path).map_err(anyhow::Error::msg)?;
        ensure!(
            selected(path, new_sparse),
            "unexpected path outside sparse selection: {path}"
        );
    }
    let files = changed(old, new);
    if files.is_empty() {
        return Ok(());
    }
    let meta = root.join(".flow");
    let stage = TempDir::with_prefix_in("stage-", &meta)?;
    for path in &files {
        if let Some(id) = new.get(*path) {
            let bytes = fetch(path, id)?;
            ensure!(
                digest(&bytes) == *id,
                "content mismatch for {path}. Retry or contact the server operator."
            );
            let staged = stage.path().join(path);
            fs::create_dir_all(staged.parent().unwrap())?;
            fs::File::create_new(staged)
                .with_context(|| {
                    format!("ambiguous path at {path}. Use a case-sensitive filesystem.")
                })?
                .write_all(&bytes)?;
        }
    }
    require_clean(root, old, old_sparse)?;
    // Ignored local files were deliberately absent from the scan. A changed
    // tree may now track one, or write underneath an ignored symlink.
    for path in &files {
        if new.contains_key(*path) && !old.contains_key(*path) {
            let parts: Vec<_> = Path::new(path).ancestors().collect();
            for part in parts.iter().rev().skip(1) {
                let candidate = root.join(part);
                ensure!(
                    !candidate.is_symlink(),
                    "cannot check out {path} through a symlink"
                );
                if candidate.is_file() && !old.contains_key(part.to_str().unwrap()) {
                    bail!(
                        "move ignored file {} before checking out {path}",
                        candidate.display()
                    );
                }
                if !candidate.is_dir() {
                    break;
                }
                if *part == Path::new(path) {
                    check_directory(root, part, old)?;
                }
            }
        }
    }
    let rescue = TempDir::with_prefix_in("recovery-", &meta)?.keep();
    let install = || -> Result<()> {
        for path in &files {
            if let Some(id) = old.get(*path) {
                let backup = rescue.join(path);
                fs::create_dir_all(backup.parent().unwrap())?;
                let file = root.join(path);
                fs::rename(&file, &backup)?;
                ensure!(
                    digest(&fs::read(backup)?) == *id,
                    "concurrent local edit of {path}"
                );
                // Allow a directory to become a file when its last child is gone.
                for dir in file.ancestors().skip(1) {
                    if dir == root || fs::remove_dir(dir).is_err() {
                        break;
                    }
                }
            }
        }
        for path in &files {
            if new.contains_key(*path) {
                let file = root.join(path);
                fs::create_dir_all(file.parent().unwrap())?;
                // Never overwrite an unexpected file, even after our dirty check.
                fs::hard_link(stage.path().join(path), file)?;
            }
        }
        Ok(())
    };
    install().with_context(|| {
        format!(
            "checkout incomplete. Inspect saved files at {}",
            rescue.display()
        )
    })?;
    fs::remove_dir_all(rescue)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
