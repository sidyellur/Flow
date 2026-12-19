//! Offline verification and recovery. Every entry point except recover runs
//! with the caller's Store lock held. No operation copies unsaved files.
use crate::working;
use anyhow::{ensure, Context, Result};
use flow_local::{validate_hash, Store, Tree, SYMLINK};
use serde::Serialize;
use std::{
    env,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

#[derive(Debug, Serialize)]
pub struct Report {
    pub head: String,
    pub operations: usize,
    pub revisions: usize,
    pub blobs: usize,
    pub branches: usize,
    pub workspaces: usize,
}

#[derive(Debug, Serialize)]
pub struct Entry {
    pub id: String,
    pub timestamp: i64,
    pub message: String,
    pub previous: Option<String>,
    pub removed: Vec<String>,
}

pub fn timeline(store: &Store, limit: usize) -> Result<Vec<Entry>> {
    let mut entries = vec![];
    let mut id = store.head().to_owned();
    let mut op = store.operation(&id)?;
    while entries.len() < limit {
        let prior = op
            .previous
            .as_deref()
            .map(|p| store.operation(p))
            .transpose()?;
        let removed = prior
            .iter()
            .flat_map(|p| p.state.workspaces.keys())
            .filter(|name| !op.state.workspaces.contains_key(*name))
            .cloned()
            .collect();
        entries.push(Entry {
            id,
            timestamp: op.timestamp,
            message: op.message,
            previous: op.previous.clone(),
            removed,
        });
        let (Some(previous), Some(parent)) = (op.previous, prior) else {
            break;
        };
        id = previous;
        op = parent;
    }
    Ok(entries)
}

/// Restore the last saved head under its old name. Activating it is a separate,
/// explicit switch so this never touches the caller's working files.
pub fn restore_workspace(store: &mut Store, name: &str) -> Result<String> {
    ensure!(
        !store.state.workspaces.contains_key(name),
        "workspace {name} already exists"
    );
    let mut op = store.operation(store.head())?;
    while let Some(previous) = op.previous {
        op = store.operation(&previous)?;
        if let Some(ws) = op.state.workspaces.remove(name) {
            store.revision(&ws.head)?;
            let head = ws.head.clone();
            store.state.workspaces.insert(name.into(), ws);
            store.persist(&format!("Recover workspace {name}"))?;
            return Ok(head);
        }
    }
    anyhow::bail!("no deleted workspace named {name} in the operation timeline")
}

// Hash-verified IDs are immutable. Checking every object's outgoing links
// covers all history without recursively walking shared ancestors per branch.
const KINDS: [&str; 3] = ["operations", "revisions", "blobs"];
type Inventory = [Vec<String>; 3];

fn audit(store: &Store) -> Result<(Report, Inventory)> {
    // Verify every physical block, including redundant copies left by a
    // crash. Avoid inflating the same blocks again in arbitrary hash order.
    store.verify_packs()?;
    let ops = store.objects("operations")?;
    let revs = store.objects("revisions")?;
    let blobs = store.objects("blobs")?;
    ensure!(
        ops.iter().any(|id| id == store.head()),
        "missing HEAD operation"
    );
    for id in &ops {
        let op = store
            .operation(id)
            .with_context(|| format!("invalid operation {id}"))?;
        if let Some(parent) = op.previous {
            ensure!(
                ops.binary_search(&parent).is_ok(),
                "operation {id} missing predecessor {parent}"
            );
        }
        let state = op.state;
        for tip in state
            .branches
            .values()
            .chain(state.workspaces.values().map(|w| &w.head))
        {
            ensure!(
                revs.binary_search(tip).is_ok(),
                "operation {id} references missing revision {tip}"
            );
        }
    }
    for id in &revs {
        let revision = store
            .revision(id)
            .with_context(|| format!("invalid revision {id}"))?;
        for parent in revision.parents {
            ensure!(
                revs.binary_search(&parent).is_ok(),
                "revision {id} missing parent {parent}"
            );
        }
        if let Some(git) = revision.git {
            ensure!(
                blobs.binary_search(&git).is_ok(),
                "revision {id} missing Git metadata {git}"
            );
        }
        if revision.tree.values().any(|e| e.mode == SYMLINK) {
            working::check_snapshot(store, &revision.tree)
                .with_context(|| format!("invalid link in revision {id}"))?;
        }
        for (path, entry) in revision.tree {
            ensure!(
                blobs.binary_search(&entry.hash).is_ok(),
                "revision {id} missing blob {} for {path}",
                entry.hash
            );
        }
    }
    for id in &blobs {
        if store.is_packed(id)? {
            continue;
        }
        store
            .blob(id)
            .with_context(|| format!("invalid blob {id}"))?;
    }
    let report = Report {
        head: store.head().into(),
        operations: ops.len(),
        revisions: revs.len(),
        blobs: blobs.len(),
        branches: store.state.branches.len(),
        workspaces: store.state.workspaces.len(),
    };
    Ok((report, [ops, revs, blobs]))
}

pub fn doctor(store: &Store) -> Result<Report> {
    Ok(audit(store)?.0)
}

// Framing: magic, HEAD, then a section per KINDS entry. Each section starts
// with the object count followed by (ID, length, compressed bytes) records.
// Integers are little-endian u64s. IDs are fixed-width ASCII. The trailer
// covers every preceding byte, including lengths and pointer metadata.
const MAGIC: &[u8; 8] = b"FLOWBK01";
const CHECKSUM: u64 = 32;

// Hash the bytes handed to the filesystem. The independent read after
// sync_all must agree, even if the initial write damaged the file on disk.
struct ArchiveWriter<'a> {
    file: &'a mut File,
    digest: blake3::Hasher,
}

impl Write for ArchiveWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.file.write(buf)?;
        self.digest.update(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn checksum(file: &mut File, bytes: u64) -> Result<blake3::Hash> {
    file.rewind()?;
    let mut digest = blake3::Hasher::new();
    ensure!(
        io::copy(&mut file.take(bytes), &mut digest)? == bytes,
        "truncated backup"
    );
    Ok(digest.finalize())
}

fn verify_checksum(file: &mut File) -> Result<u64> {
    let length = file
        .metadata()?
        .len()
        .checked_sub(CHECKSUM)
        .context("truncated backup")?;
    let actual = checksum(file, length)?;
    let mut expected = [0; CHECKSUM as usize];
    file.read_exact(&mut expected)?;
    ensure!(actual.as_bytes() == &expected, "backup checksum mismatch");
    file.rewind()?;
    Ok(length)
}

fn parent(path: &Path) -> Result<PathBuf> {
    let dir = path
        .parent()
        .context("specify a new file or directory name")?;
    let name = path.file_name().context("choose a new destination name")?;
    ensure!(
        !name.eq_ignore_ascii_case(".git") && !name.eq_ignore_ascii_case(".flow"),
        "choose a destination outside repository metadata"
    );
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let dir = dir
        .canonicalize()
        .with_context(|| format!("check destination parent {}", dir.display()))?;
    for ancestor in dir.ancestors() {
        let git = ancestor.join(".git");
        ensure!(
            ancestor.join(".flow").symlink_metadata().is_err()
                && !git.is_file()
                && !git.is_symlink()
                && !git.join("HEAD").exists()
                && !ancestor.file_name().is_some_and(|name| {
                    name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".flow")
                }),
            "choose a destination outside any Flow or Git working copy"
        );
    }
    Ok(dir)
}

fn fresh(path: &Path) -> Result<()> {
    ensure!(
        !path.try_exists()? && !path.is_symlink(),
        "{} already exists. Choose a fresh destination.",
        path.display()
    );
    Ok(())
}

pub fn backup(store: &Store, destination: &Path) -> Result<Report> {
    let dir = parent(destination)?;
    fresh(destination)?;
    let (report, inventory) = audit(store)?;
    let mut temp = NamedTempFile::new_in(&dir)?;
    let mut out = ArchiveWriter {
        file: temp.as_file_mut(),
        digest: blake3::Hasher::new(),
    };
    out.write_all(MAGIC)?;
    out.write_all(store.head().as_bytes())?;
    for (kind, mut ids) in KINDS.into_iter().zip(inventory) {
        if kind == "blobs" {
            store.order_for_backup(&mut ids)?;
        }
        let base = store.root.join(".flow").join(kind);
        out.write_all(&(ids.len() as u64).to_le_bytes())?;
        for id in ids {
            out.write_all(id.as_bytes())?;
            if kind == "blobs" {
                if let Some(frame) = store.archive_blob(&id)? {
                    out.write_all(&(frame.len() as u64).to_le_bytes())?;
                    out.write_all(&frame)?;
                    continue;
                }
            }
            let mut source = File::open(base.join(&id[..2]).join(&id))?;
            let size = source.metadata()?.len();
            out.write_all(&size.to_le_bytes())?;
            ensure!(
                io::copy(&mut source, &mut out)? == size,
                "object changed during backup: {id}"
            );
        }
    }
    out.file.write_all(out.digest.finalize().as_bytes())?;
    out.file.sync_all()?;
    verify_checksum(out.file)?;
    temp.persist_noclobber(destination)?;
    File::open(dir)?.sync_all()?;
    Ok(report)
}

pub fn auto_backup(store: &Store) -> Result<Option<PathBuf>> {
    let Some(dir) = env::var_os("FLOW_BACKUP_DIR") else {
        return Ok(None);
    };
    let dir = PathBuf::from(dir);
    ensure!(
        dir.is_absolute(),
        "set FLOW_BACKUP_DIR to an absolute directory path"
    );
    let file = dir.join(format!("{}.flowbackup", store.head()));
    backup(store, &file)?;
    Ok(Some(file))
}

fn read_id(input: &mut impl Read) -> Result<String> {
    let mut raw = [0; 64];
    input.read_exact(&mut raw)?;
    let id = std::str::from_utf8(&raw)?;
    validate_hash(id)?;
    Ok(id.into())
}

fn read_number(input: &mut impl Read) -> Result<u64> {
    let mut number = [0; 8];
    input.read_exact(&mut number)?;
    Ok(u64::from_le_bytes(number))
}

fn unpack(file: &mut File, stage: &Path) -> Result<()> {
    let length = verify_checksum(file)?;
    let mut input = file.take(length);
    let mut magic = [0; 8];
    input.read_exact(&mut magic)?;
    ensure!(&magic == MAGIC, "unsupported Flow backup format");
    let head = read_id(&mut input)?;
    let meta = stage.join(".flow");
    fs::create_dir(&meta)?;
    let mut ignore = File::create_new(meta.join(".gitignore"))?;
    ignore.write_all(b"*\n")?;
    ignore.sync_all()?;
    for kind in KINDS {
        let directory = meta.join(kind);
        fs::create_dir(&directory)?;
        let count = read_number(&mut input)?;
        ensure!(count <= input.limit() / 72, "invalid {kind} count");
        for _ in 0..count {
            // Only validated hex IDs become path components.
            let id = read_id(&mut input)?;
            let size = read_number(&mut input)?;
            ensure!(size <= input.limit(), "invalid {kind} object size");
            let shard = directory.join(&id[..2]);
            fs::create_dir_all(&shard)?;
            let mut output = File::create_new(shard.join(&id))?;
            ensure!(
                io::copy(&mut input.by_ref().take(size), &mut output)? == size,
                "truncated {kind} object {id}"
            );
            output.sync_all()?;
        }
        for entry in fs::read_dir(&directory)? {
            File::open(entry?.path())?.sync_all()?;
        }
        File::open(directory)?.sync_all()?;
    }
    ensure!(input.limit() == 0, "extra bytes in backup");
    let mut pointer = File::create_new(meta.join("HEAD"))?;
    writeln!(pointer, "{head}")?;
    pointer.sync_all()?;
    File::open(meta)?.sync_all()?;
    Ok(())
}

pub fn recover(source: &Path, destination: &Path) -> Result<Report> {
    fresh(destination)?;
    let dir = parent(destination)?;
    ensure!(
        fs::symlink_metadata(source)?.is_file(),
        "choose a regular backup file"
    );
    let mut staging = tempfile::Builder::new();
    staging.prefix(".flow-recover-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staging.permissions(fs::Permissions::from_mode(0o700));
    }
    let stage = staging.tempdir_in(&dir)?;
    unpack(&mut File::open(source)?, stage.path()).context("cannot read Flow backup")?;
    let store = Store::open(stage.path())?;
    let report = doctor(&store)?;
    let active = store.revision(&store.state.workspaces[&store.state.active].head)?;
    drop(store);

    // Claim a *new* directory, even on platforms where rename would silently
    // replace an existing empty directory. The backup remains usable on error.
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(destination)?;
    fs::rename(stage.path().join(".flow"), destination.join(".flow"))?;
    File::open(destination)?.sync_all()?;
    File::open(dir)?.sync_all()?;
    let restored = Store::open(destination)?;
    working::checkout(&restored, &Tree::new(), &active.tree).context(
        "history restored, but checkout failed. Keep the backup and retry in a new directory",
    )?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flow_local::{Revision, Workspace};
    use tempfile::TempDir;

    #[test]
    fn verifies_index_and_all_chunks_of_a_large_snapshot() -> Result<()> {
        let repo = TempDir::new()?;
        let mut store = Store::init(repo.path())?;
        let hash = store.put_blob(b"shared bytes")?;
        let tree = (0..1500)
            .map(|i| {
                (
                    format!("test/{i}"),
                    flow_local::Entry {
                        hash: hash.clone(),
                        mode: flow_local::REGULAR,
                    },
                )
            })
            .collect();
        let head = store.put_revision(&Revision {
            parents: vec![store.state.branches["main"].clone()],
            author: "User".into(),
            timestamp: 1,
            message: "Many files".into(),
            tree,
            git: None,
        })?;
        store.state.branches.insert("main".into(), head);
        store.persist("Publish")?;
        let before = doctor(&store)?;
        // File content, tree index and at least two chunks.
        assert!(before.blobs >= 4);
        for id in store.objects("blobs")? {
            if id != hash {
                let path = repo.path().join(".flow/blobs").join(&id[..2]).join(&id);
                let bytes = fs::read(&path)?;
                fs::remove_file(&path)?;
                assert!(doctor(&store).is_err(), "missing snapshot blob {id}");
                fs::write(path, bytes)?;
            }
        }
        assert_eq!(doctor(&store)?.blobs, before.blobs);
        Ok(())
    }

    #[test]
    fn verifies_secondary_parents_and_imported_git_metadata() -> Result<()> {
        let repo = TempDir::new()?;
        let mut store = Store::init(repo.path())?;
        let initial = store.state.branches["main"].clone();
        let commit = store.put_blob(b"original Git commit")?;
        let second = store.put_revision(&Revision {
            parents: vec![initial.clone()],
            author: "User".into(),
            timestamp: 1,
            message: "Imported".into(),
            tree: Tree::new(),
            git: Some(commit.clone()),
        })?;
        let merge = store.put_revision(&Revision {
            parents: vec![initial, second.clone()],
            author: "User".into(),
            timestamp: 2,
            message: "Merge".into(),
            tree: Tree::new(),
            git: None,
        })?;
        store.state.branches.insert("main".into(), merge);
        store.persist("Import")?;
        assert_eq!(doctor(&store)?.revisions, 3);
        let meta = repo.path().join(".flow");
        fs::remove_file(meta.join("blobs").join(&commit[..2]).join(commit))?;
        assert!(doctor(&store)
            .unwrap_err()
            .to_string()
            .contains("Git metadata"));
        fs::remove_file(meta.join("revisions").join(&second[..2]).join(second))?;
        assert!(doctor(&store)
            .unwrap_err()
            .to_string()
            .contains("missing parent"));
        Ok(())
    }

    #[test]
    fn complete_round_trip_preserves_deleted_workspaces() -> Result<()> {
        let tmp = TempDir::new()?;
        let project = tmp.path().join("project");
        fs::create_dir(&project)?;
        let mut store = Store::init(&project)?;
        let ws: Workspace = store.state.workspaces["default"].clone();
        store.state.workspaces.insert("other".into(), ws.clone());
        store.persist("Add")?;
        store.state.workspaces.remove("other");
        store.persist("Remove")?;
        let file = tmp.path().join("archive");
        let dst = tmp.path().join("recovered");
        let snapshot = backup(&store, &file)?;
        assert_eq!(snapshot.head, recover(&file, &dst)?.head);
        let mut recovered = Store::open(&dst)?;
        assert_eq!(timeline(&recovered, 1)?[0].removed, ["other"]);
        assert_eq!(restore_workspace(&mut recovered, "other")?, ws.head);
        assert!(restore_workspace(&mut recovered, "other").is_err());
        assert_eq!(recovered.state.active, "default");
        assert_eq!(doctor(&recovered)?.operations, 4);
        Ok(())
    }

    #[test]
    fn checksum_alone_does_not_authorize_invalid_restore_paths() -> Result<()> {
        let tmp = TempDir::new()?;
        let file = tmp.path().join("archive");
        let mut payload = MAGIC.to_vec();
        payload.extend_from_slice(&[b'a'; 64]); // HEAD
        payload.extend_from_slice(&1u64.to_le_bytes()); // one operation
        payload.extend_from_slice(&[b'/'; 64]); // invalid ID
        payload.extend_from_slice(&0u64.to_le_bytes());
        let digest = blake3::hash(&payload);
        payload.extend_from_slice(digest.as_bytes());
        fs::write(&file, payload)?;
        let dest = tmp.path().join("recovered");
        let err = recover(&file, &dest).unwrap_err();
        assert!(format!("{err:#}").contains("hexadecimal"));
        assert!(!dest.exists());
        Ok(())
    }

    #[test]
    fn archive_with_valid_checksum_still_needs_a_complete_history() -> Result<()> {
        let tmp = TempDir::new()?;
        let repo = tmp.path().join("project");
        fs::create_dir(&repo)?;
        let store = Store::init(&repo)?;
        let file = tmp.path().join("archive");
        backup(&store, &file)?;
        let mut payload = fs::read(&file)?;
        payload.truncate(payload.len() - CHECKSUM as usize);
        // Substitute a well-formed but nonexistent operation as HEAD.
        payload[MAGIC.len()..MAGIC.len() + 64].fill(b'0');
        let digest = blake3::hash(&payload);
        payload.extend_from_slice(digest.as_bytes());
        fs::write(&file, payload)?;
        let dest = tmp.path().join("restored");
        assert!(recover(&file, &dest).is_err());
        assert!(!dest.exists());
        Ok(())
    }
}
