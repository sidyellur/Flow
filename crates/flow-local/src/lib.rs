//! Standalone, offline storage. All mutations are serialized by an OS lock.
//! Objects are immutable. A single durable replacement of HEAD publishes a
//! fully written operation and its previous-operation link in one step.
use anyhow::{ensure, Context, Result};
use flow_core::{validate_path, MAX_BLOB_BYTES};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;

pub const REGULAR: u32 = 0o100644;
pub const EXECUTABLE: u32 = 0o100755;
pub const SYMLINK: u32 = 0o120000;
const MAX_METADATA: usize = 256 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub hash: String,
    pub mode: u32,
}

pub type Tree = BTreeMap<String, Entry>;

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Revision {
    pub parents: Vec<String>,
    pub author: String,
    pub timestamp: i64,
    pub message: String,
    pub tree: Tree,
    /// Optional blob ID for the original commit payload in an imported history.
    #[serde(default)]
    pub git: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Workspace {
    pub branch: String,
    pub head: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub branches: BTreeMap<String, String>,
    pub workspaces: BTreeMap<String, Workspace>,
    pub active: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Operation {
    pub previous: Option<String>,
    pub timestamp: i64,
    pub message: String,
    pub state: State,
}

pub struct Store {
    pub root: PathBuf,
    pub state: State,
    meta: PathBuf,
    head: String,
    _lock: File,
}

fn now() -> Result<i64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64)
}

fn is_hex(id: &str) -> bool {
    id.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn validate_hash(id: &str) -> Result<()> {
    ensure!(
        id.len() == 64 && is_hex(id),
        "expected a 64-character lowercase hexadecimal object ID"
    );
    Ok(())
}

fn validate_name(path: &str) -> Result<()> {
    validate_path(path)
        .map_err(anyhow::Error::msg)
        .with_context(|| format!("invalid path {path:?}"))
}

pub fn validate_tree(tree: &Tree) -> Result<()> {
    for (path, entry) in tree {
        validate_name(path)?;
        validate_hash(&entry.hash)?;
        ensure!(
            matches!(entry.mode, REGULAR | EXECUTABLE | SYMLINK),
            "unsupported mode at {path}"
        );
        for (index, _) in path.match_indices('/') {
            ensure!(
                !tree.contains_key(&path[..index]),
                "file and directory overlap at {path}"
            );
        }
    }
    Ok(())
}

fn validate_revision(revision: &Revision) -> Result<()> {
    for id in revision.parents.iter().chain(&revision.git) {
        validate_hash(id)?;
    }
    validate_tree(&revision.tree)
}

fn validate_state(state: &State) -> Result<()> {
    ensure!(
        state.workspaces.contains_key(&state.active),
        "active workspace missing"
    );
    for (branch, head) in &state.branches {
        validate_name(branch)?;
        validate_hash(head)?;
    }
    for (name, workspace) in &state.workspaces {
        validate_name(name)?;
        ensure!(
            state.branches.contains_key(&workspace.branch),
            "workspace {name} has no branch"
        );
        validate_hash(&workspace.head)?;
    }
    Ok(())
}

fn directory(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)
            .with_context(|| format!("missing directory {}", path.display()))?
            .is_dir(),
        "invalid metadata directory or symlink at {}",
        path.display()
    );
    Ok(())
}

fn regular(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)
            .with_context(|| format!("missing file {}", path.display()))?
            .is_file(),
        "invalid metadata file or symlink at {}",
        path.display()
    );
    Ok(())
}

fn sync(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn read_head(meta: &Path) -> Result<String> {
    let path = meta.join("HEAD");
    regular(&path)?;
    let mut value = String::new();
    File::open(path)?.take(66).read_to_string(&mut value)?;
    let id = value.strip_suffix('\n').unwrap_or(&value);
    validate_hash(id).context("invalid .flow/HEAD")?;
    Ok(id.to_owned())
}

fn lock(meta: &Path) -> Result<File> {
    directory(meta)?;
    let path = meta.join("lock");
    let file = match File::create_new(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            regular(&path)?;
            File::options().read(true).write(true).open(&path)?
        }
        Err(e) => return Err(e.into()),
    };
    file.try_lock()
        .context("another Flow operation is active. Retry when it finishes.")?;
    Ok(file)
}

impl Store {
    pub fn is_local(root: &Path) -> bool {
        ["HEAD", "operations"]
            .iter()
            .any(|name| root.join(".flow").join(name).symlink_metadata().is_ok())
    }

    /// Create the repository in a pre-existing working directory. Never
    /// replace an existing .flow of any type, including a broken symlink.
    pub fn init(root: &Path) -> Result<Self> {
        let root = root.canonicalize()?;
        let meta = root.join(".flow");
        fs::create_dir(&meta).context("cannot create .flow; check for an existing repository")?;
        // Keep private local history out of an enclosing Git working tree.
        let mut ignore = File::create_new(meta.join(".gitignore"))?;
        ignore.write_all(b"*\n")?;
        ignore.sync_all()?;
        let guard = lock(&meta)?;
        for kind in ["operations", "revisions", "blobs"] {
            fs::create_dir(meta.join(kind))?;
        }
        sync(&root)?;
        let mut store = Self {
            root,
            meta,
            _lock: guard,
            head: String::new(),
            state: State {
                active: "default".into(),
                workspaces: BTreeMap::new(),
                branches: BTreeMap::new(),
            },
        };
        let id = store.put_revision(&Revision {
            parents: vec![],
            timestamp: now()?,
            author: "Flow".into(),
            message: "Initialize repository".into(),
            tree: Tree::new(),
            git: None,
        })?;
        store.state.branches.insert("main".into(), id.clone());
        store.state.workspaces.insert(
            "default".into(),
            Workspace {
                branch: "main".into(),
                head: id,
            },
        );
        store.persist("Initialize repository")?;
        Ok(store)
    }

    pub fn open(root: &Path) -> Result<Self> {
        Self::load(root, None)
    }

    /// Publish a recovery operation based on a known-good journal entry.
    /// Recovering a valid HEAD keeps the previous operation reachable too.
    pub fn recover(root: &Path, id: &str) -> Result<Self> {
        Self::load(root, Some(id))
    }

    fn load(root: &Path, recovery: Option<&str>) -> Result<Self> {
        let root = root.canonicalize()?;
        let meta = root.join(".flow");
        let guard = lock(&meta)?;
        let mut store = Self {
            root,
            meta,
            _lock: guard,
            head: String::new(),
            state: State {
                active: String::new(),
                branches: BTreeMap::new(),
                workspaces: BTreeMap::new(),
            },
        };
        for kind in ["operations", "revisions", "blobs"] {
            store.kind_dir(kind)?;
        }
        let old = read_head(&store.meta);
        if let Some(id) = recovery {
            store.state = store.operation(id)?.state;
            store.head = old
                .ok()
                .filter(|head| store.operation(head).is_ok())
                .unwrap_or_else(|| id.into());
            store.write_operation(&format!("Recover {id}"))?;
        } else {
            let recovery = "Cannot read local history. Use 'flow recover BACKUP NEW_DIRECTORY' with a trusted backup.";
            store.head = old.context(recovery)?;
            store.state = store.operation(&store.head).context(recovery)?.state;
        }
        Ok(store)
    }

    pub fn head(&self) -> &str {
        &self.head
    }

    fn kind_dir(&self, kind: &str) -> Result<PathBuf> {
        ensure!(
            matches!(kind, "operations" | "revisions" | "blobs"),
            "unknown object kind"
        );
        directory(&self.meta)?;
        let root = self.meta.join(kind);
        directory(&root)?;
        Ok(root)
    }

    fn path(&self, kind: &str, id: &str, create: bool) -> Result<PathBuf> {
        validate_hash(id)?;
        let root = self.kind_dir(kind)?;
        let shard = root.join(&id[..2]);
        if create {
            match fs::create_dir(&shard) {
                Ok(()) => sync(&root)?,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
        }
        directory(&shard)?;
        Ok(shard.join(id))
    }

    /// Validate every referenced object, checking each shard only once per
    /// batch. This avoids three extra filesystem lookups per file on a save.
    fn check_links<'a>(&self, kind: &str, ids: impl Iterator<Item = &'a String>) -> Result<()> {
        let root = self.kind_dir(kind)?;
        let mut previous = None;
        for id in ids.collect::<BTreeSet<_>>() {
            validate_hash(id)?;
            let shard = &id[..2];
            if previous != Some(shard) {
                directory(&root.join(shard))?;
                previous = Some(shard);
            }
            regular(&root.join(shard).join(id))?;
        }
        Ok(())
    }

    pub fn objects(&self, kind: &str) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for item in fs::read_dir(self.kind_dir(kind)?)? {
            let item = item?;
            let dir = item
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid shard name"))?;
            ensure!(
                dir.len() == 2 && is_hex(&dir) && item.file_type()?.is_dir(),
                "invalid {kind} shard {dir}"
            );
            for file in fs::read_dir(item.path())? {
                let file = file?;
                let id = file
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("invalid object name"))?;
                ensure!(
                    id.starts_with(&dir) && file.file_type()?.is_file(),
                    "invalid {kind} object {id}"
                );
                validate_hash(&id)?;
                ids.push(id);
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    fn read_object(&self, kind: &str, id: &str) -> Result<Vec<u8>> {
        let path = self.path(kind, id, false)?;
        regular(&path)?;
        let mut bytes = Vec::new();
        let limit = limit(kind);
        let mut decoder = zstd::stream::Decoder::new(File::open(path)?)?;
        decoder.window_log_max(27)?;
        decoder.take(limit as u64 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= limit, "{kind} object exceeds size limit");
        ensure!(
            blake3::hash(&bytes).to_hex().as_str() == id,
            "corrupt {kind} object {id}"
        );
        Ok(bytes)
    }

    fn put_object(&self, kind: &str, bytes: &[u8]) -> Result<String> {
        ensure!(
            bytes.len() <= limit(kind),
            "{kind} object exceeds size limit"
        );
        let id = blake3::hash(bytes).to_hex().to_string();
        let path = self.path(kind, &id, true)?;
        if path.try_exists()? {
            self.read_object(kind, &id)?;
            return Ok(id);
        }
        // Stage outside the shard. A terminated write never leaves a partial
        // object inside the enumerated object set.
        let mut file = NamedTempFile::new_in(&self.meta)?;
        if bytes.len() <= 1024 * 1024 {
            // Skip streaming buffer setup for small files.
            file.write_all(&zstd::bulk::compress(bytes, 3)?)?;
        } else {
            zstd::stream::copy_encode(bytes, file.as_file_mut(), 3)?;
        }
        file.as_file().sync_all()?;
        file.persist_noclobber(&path)?;
        sync(path.parent().unwrap())?;
        Ok(id)
    }

    pub fn put_blob(&self, bytes: &[u8]) -> Result<String> {
        self.put_object("blobs", bytes)
    }
    pub fn blob(&self, id: &str) -> Result<Vec<u8>> {
        self.read_object("blobs", id)
    }

    pub fn put_revision(&self, rev: &Revision) -> Result<String> {
        validate_revision(rev)?;
        self.check_links("revisions", rev.parents.iter())?;
        self.check_links("blobs", rev.tree.values().map(|e| &e.hash).chain(&rev.git))?;
        self.put_object("revisions", &serde_json::to_vec(rev)?)
    }

    pub fn revision(&self, id: &str) -> Result<Revision> {
        let rev = serde_json::from_slice(&self.read_object("revisions", id)?)?;
        validate_revision(&rev)?;
        Ok(rev)
    }

    pub fn operation(&self, id: &str) -> Result<Operation> {
        let op: Operation = serde_json::from_slice(&self.read_object("operations", id)?)?;
        validate_state(&op.state)?;
        if let Some(previous) = &op.previous {
            validate_hash(previous)?;
        }
        Ok(op)
    }

    pub fn persist(&mut self, message: &str) -> Result<()> {
        directory(&self.meta)?;
        if self.head.is_empty() {
            ensure!(
                !self.meta.join("HEAD").try_exists()?,
                "repository already initialized"
            );
        } else {
            ensure!(
                read_head(&self.meta)? == self.head,
                "stale repository state"
            );
        }
        self.write_operation(message)
    }

    fn write_operation(&mut self, message: &str) -> Result<()> {
        validate_state(&self.state)?;
        self.check_links(
            "revisions",
            self.state
                .branches
                .values()
                .chain(self.state.workspaces.values().map(|w| &w.head)),
        )?;
        let op = Operation {
            previous: (!self.head.is_empty()).then(|| self.head.clone()),
            timestamp: now()?,
            message: message.into(),
            state: self.state.clone(),
        };
        let id = self.put_object("operations", &serde_json::to_vec(&op)?)?;
        let path = self.meta.join("HEAD");
        if path.try_exists()? || path.is_symlink() {
            regular(&path)?;
        }
        let mut temp = NamedTempFile::new_in(&self.meta)?;
        writeln!(temp, "{id}")?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        sync(&self.meta)?;
        self.head = id;
        Ok(())
    }
}

fn limit(kind: &str) -> usize {
    if kind == "blobs" {
        MAX_BLOB_BYTES
    } else {
        MAX_METADATA
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_history_keeps_every_snapshot_and_mode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = Store::init(dir.path())?;
        let initial = db.head().to_owned();
        let original = db.state.clone();
        let hash = db.put_blob(b"file\0data")?;
        let git = db.put_blob(&[0xc0, 0xff, 0xee])?;
        assert_eq!(db.put_blob(b"file\0data")?, hash);
        let tree = Tree::from([
            (
                "a/script".into(),
                Entry {
                    hash: hash.clone(),
                    mode: EXECUTABLE,
                },
            ),
            (
                "b".into(),
                Entry {
                    hash: hash.clone(),
                    mode: REGULAR,
                },
            ),
            (
                "link".into(),
                Entry {
                    hash: db.put_blob(b"b")?,
                    mode: SYMLINK,
                },
            ),
        ]);
        let revision = Revision {
            parents: vec![original.branches["main"].clone()],
            author: "author".into(),
            message: String::new(),
            timestamp: -1,
            tree,
            git: Some(git),
        };
        let id = db.put_revision(&revision)?;
        assert_eq!(db.put_revision(&revision)?, id);
        db.state.branches.insert("nested/branch".into(), id.clone());
        db.state.workspaces.insert(
            "feature".into(),
            Workspace {
                branch: "nested/branch".into(),
                head: id.clone(),
            },
        );
        db.state.active = "feature".into();
        db.persist("Switch workspace")?;
        let next = db.head().to_owned();
        let saved = db.state.clone();
        drop(db);

        let db = Store::open(dir.path())?;
        assert_eq!(db.head(), next);
        assert_eq!(db.state, saved);
        assert_eq!(db.operation(&initial)?.state, original);
        assert_eq!(
            db.operation(&next)?.previous.as_deref(),
            Some(initial.as_str())
        );
        assert_eq!(db.objects("operations")?.len(), 2);
        assert_eq!(db.objects("blobs")?.len(), 3);
        assert_eq!(db.objects("revisions")?.len(), 2);
        assert_eq!(db.revision(&id)?, revision);
        assert_eq!(db.blob(&hash)?, b"file\0data");
        Ok(())
    }

    #[test]
    fn single_writer_and_unpublished_objects_never_move_head() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = Store::init(dir.path())?;
        assert_eq!(fs::read(db.meta.join(".gitignore"))?, b"*\n");
        assert!(Store::init(dir.path()).is_err());
        assert!(Store::open(dir.path()).is_err());
        let old = db.head().to_owned();
        let before = db.state.clone();
        db.put_blob(b"unpublished")?;
        db.state.branches.insert("main".into(), "0".repeat(64));
        assert!(db.persist("unknown revision").is_err());
        db.state = before.clone();
        db.state.active = "missing".into();
        assert!(db.persist("missing workspace").is_err());
        drop(db);
        let db = Store::open(dir.path())?;
        assert_eq!(db.head(), old);
        assert_eq!(db.state, before);
        Ok(())
    }

    #[test]
    fn streaming_and_empty_blob_round_trips() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Store::init(dir.path())?;
        for content in [Vec::new(), vec![b'c'; 1024 * 1024 + 1]] {
            let id = db.put_blob(&content)?;
            assert_eq!(db.blob(&id)?, content);
        }
        let mut rev = db.revision(&db.state.branches["main"])?;
        rev.git = Some("e".repeat(64));
        assert!(db.put_revision(&rev).is_err());
        rev.git = None;
        rev.parents.push("f".repeat(64));
        assert!(db.put_revision(&rev).is_err());
        Ok(())
    }

    #[test]
    fn recovery_after_lost_or_torn_head_preserves_journal() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = Store::init(dir.path())?;
        let first = db.head().to_owned();
        let initial = db.state.clone();
        db.state
            .branches
            .insert("side".into(), initial.branches["main"].clone());
        db.persist("branch")?;
        let second = db.head().to_owned();
        fs::write(db.meta.join("HEAD"), b"torn")?;
        assert!(db.persist("stale writer").is_err());
        drop(db);
        assert!(Store::open(dir.path()).is_err());
        let db = Store::recover(dir.path(), &second)?;
        assert_eq!(db.operation(db.head())?.previous, Some(second.clone()));
        assert!(db.state.branches.contains_key("side"));
        drop(db);
        let db = Store::recover(dir.path(), &first)?;
        assert_eq!(db.state, initial);
        assert!(db.operation(&second)?.state.branches.contains_key("side"));
        fs::rename(db.meta.join("HEAD"), db.meta.join("HEAD.old"))?;
        drop(db);
        assert!(Store::is_local(dir.path()));
        assert!(Store::open(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn detects_content_tampering_and_malformed_objects() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Store::init(dir.path())?;
        let hash = db.put_blob(b"sample")?;
        let path = db.path("blobs", &hash, false)?;
        fs::write(&path, zstd::stream::encode_all(&b"other"[..], 3)?)?;
        assert!(db.blob(&hash).is_err());
        assert!(db.put_blob(b"sample").is_err());
        assert!(db.blob(&"../".repeat(30)).is_err());
        assert!(db.objects("../blobs").is_err());
        fs::write(path.with_file_name("malformed"), b"")?;
        assert!(db.objects("blobs").is_err());
        Ok(())
    }

    #[test]
    fn tree_rejects_unsafe_paths_bad_ids_and_inconsistent_file_modes() {
        let item = Entry {
            hash: "a".repeat(64),
            mode: REGULAR,
        };
        for name in ["../escape", "a/.git/config", ".flow/blobs/foo", "a//b"] {
            assert!(validate_tree(&Tree::from([(name.into(), item.clone())])).is_err());
        }
        let nested = Tree::from([("a".into(), item.clone()), ("a/b".into(), item.clone())]);
        assert!(validate_tree(&nested).is_err());
        for invalid in [
            Entry {
                hash: "A".repeat(64),
                mode: REGULAR,
            },
            Entry { mode: 0, ..item },
        ] {
            assert!(validate_tree(&Tree::from([("a".into(), invalid)])).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_inside_metadata() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let db = Store::init(dir.path())?;
        let hash = db.put_blob(b"sample")?;
        let shard = db.meta.join("blobs").join(&hash[..2]);
        let hidden = dir.path().join("outside");
        fs::rename(&shard, &hidden)?;
        symlink(&hidden, &shard)?;
        assert!(db.objects("blobs").is_err());
        assert!(db.blob(&hash).is_err());
        assert!(db.put_blob(b"sample").is_err());
        let head = db.meta.join("HEAD");
        let pointer = dir.path().join("pointer");
        fs::rename(&head, &pointer)?;
        symlink(pointer, head)?;
        drop(db);
        assert!(Store::open(dir.path()).is_err());
        Ok(())
    }
}
