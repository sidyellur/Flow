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
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;

pub use flow_core::{FileEntry as Entry, EXECUTABLE, REGULAR, SYMLINK};
const MAX_METADATA: usize = 256 * 1024 * 1024;
const FORMAT: u32 = 1;
const CHUNK_ENTRIES: usize = 1024;
const CHUNK_BYTES: usize = 8 * 1024 * 1024;
const MAX_CHUNKS: usize = 32768;
const INDEX_BYTES: usize = MAX_CHUNKS * 68;

pub type Tree = BTreeMap<String, Entry>;

/// Check the actual destination. Two directories on the same machine can
/// have different case semantics, even on a single filesystem.
pub fn require_case_sensitive(directory: &Path) -> Result<()> {
    let probe = tempfile::Builder::new()
        .prefix(".flow-case-")
        .suffix(".a")
        .tempfile_in(directory)
        .with_context(|| format!("cannot check case sensitivity in {}", directory.display()))?;
    // Only the extension changes. Never write to or follow the alternate name.
    let lookup = fs::symlink_metadata(probe.path().with_extension("A"));
    probe
        .close()
        .context("removing the case-sensitivity probe")?;
    match lookup {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).context("checking the case of the destination filename"),
        Ok(_) => anyhow::bail!(
            "Flow needs a case-sensitive filesystem. The directory {} treats A and a as the same name. On macOS use an APFS (Case-sensitive) volume or disk image.",
            directory.display()
        ),
    }
}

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

/// The header always has constant-size snapshot linkage. The two-level
/// representation has no recursive pointers and bounds decompression work.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Snapshot {
    Empty,
    Single(String),
    Index(String),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: u32,
    parents: Vec<String>,
    author: String,
    timestamp: i64,
    message: String,
    git: Option<String>,
    snapshot: Snapshot,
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
    pub format: u32,
    pub previous: Option<String>,
    pub timestamp: i64,
    pub message: String,
    pub state: State,
}

mod pack;
mod transaction;

pub struct Store {
    packs: pack::Packs,
    pending: Mutex<Option<transaction::Batch>>,
    // At most one snapshot, verified under the current repository lock.
    // Used only to avoid decompressing identical chunks again on save.
    verified_chunks: Mutex<BTreeSet<String>>,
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
    // Fixed-size object IDs are overwhelmingly valid. Avoid branching
    // on each digit and let the compiler check whole runs at once.
    id.bytes().fold(true, |ok, b| {
        ok & (b.is_ascii_digit() | (b'a'..=b'f').contains(&b))
    })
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

fn validate_entry(path: &str, entry: &Entry) -> Result<()> {
    validate_name(path)?;
    validate_hash(&entry.hash)?;
    ensure!(
        matches!(entry.mode, REGULAR | EXECUTABLE | SYMLINK),
        "unsupported mode at {path}"
    );
    Ok(())
}

fn validate_structure(tree: &Tree) -> Result<()> {
    let mut previous = "";
    for path in tree.keys() {
        for (index, _) in path.match_indices('/') {
            // A common directory prefix was checked on its first entry.
            if previous.starts_with(&path[..=index]) {
                continue;
            }
            ensure!(
                !tree.contains_key(&path[..index]),
                "file and directory overlap at {path}"
            );
        }
        previous = path;
    }
    Ok(())
}

pub fn validate_tree(tree: &Tree) -> Result<()> {
    for (path, entry) in tree {
        validate_entry(path, entry)?;
    }
    validate_structure(tree)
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
    // Only remove Flow-owned, uniquely named temporaries under the exclusive
    // checkout lock. Old recovery directories may contain the only local copy.
    for item in fs::read_dir(meta)? {
        let item = item?;
        let name = item.file_name();
        let name = name.to_string_lossy();
        if [".flow-tmp-", ".pack-"].iter().any(|prefix| {
            name.strip_prefix(prefix).is_some_and(|suffix| {
                suffix.len() == 6 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
            })
        }) && item.file_type()?.is_file()
        {
            fs::remove_file(item.path())?;
        }
    }
    Ok(file)
}

impl Store {
    /// Files staged in metadata have private, recognizable names so that
    /// opening after a crash can remove them without touching user paths.
    pub fn temporary(&self) -> Result<NamedTempFile> {
        Ok(tempfile::Builder::new()
            .prefix(".flow-tmp-")
            .tempfile_in(&self.meta)?)
    }

    /// Publication can succeed even if the subsequent directory sync fails.
    pub fn published_head(&self) -> Result<String> {
        read_head(&self.meta)
    }

    pub fn is_local(root: &Path) -> bool {
        ["HEAD", "operations"]
            .iter()
            .any(|name| root.join(".flow").join(name).symlink_metadata().is_ok())
    }

    /// Create the repository in a pre-existing working directory. Never
    /// replace an existing .flow of any type, including a broken symlink.
    pub fn init(root: &Path) -> Result<Self> {
        let root = root.canonicalize()?;
        require_case_sensitive(&root)?;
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
            packs: Default::default(),
            pending: Default::default(),
            verified_chunks: Default::default(),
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
            packs: Default::default(),
            pending: Default::default(),
            verified_chunks: Default::default(),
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
                Ok(()) => {
                    if self.pending.lock().unwrap().is_none() {
                        sync(&root)?;
                    }
                }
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
        let loose = self.unpacked_ids(kind, ids)?;
        let pending = self.pending.lock().unwrap();
        for id in loose {
            validate_hash(id)?;
            let shard = &id[..2];
            if previous != Some(shard) {
                directory(&root.join(shard))?;
                previous = Some(shard);
            }
            let path = root.join(shard).join(id);
            if !pending.as_ref().is_some_and(|batch| batch.contains(&path)) {
                regular(&path)?;
            }
        }
        Ok(())
    }

    pub fn objects(&self, kind: &str) -> Result<Vec<String>> {
        let mut ids = self.loose_objects(kind)?;
        ids.extend(self.packed_ids(kind)?);
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    fn loose_objects(&self, kind: &str) -> Result<Vec<String>> {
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
        validate_hash(id)?;
        let max = limit(kind);
        match self.packed_object(kind, id, max)? {
            Some(bytes) => Ok(bytes),
            None => self.read_loose(kind, id, max),
        }
    }

    // Snapshot chunks are normally loose. Inspecting a new snapshot
    // should not load the entire catalog of historical packed blobs.
    fn read_snapshot(&self, id: &str, max: usize) -> Result<Vec<u8>> {
        match self.read_loose("blobs", id, max) {
            Err(e)
                if e.downcast_ref::<io::Error>()
                    .is_some_and(|err| err.kind() == io::ErrorKind::NotFound) =>
            {
                self.packed_object("blobs", id, max)?.ok_or(e)
            }
            result => result,
        }
    }

    fn read_loose(&self, kind: &str, id: &str, max: usize) -> Result<Vec<u8>> {
        let path = self.path(kind, id, false)?;
        let staged = match self.pending.lock().unwrap().as_ref() {
            Some(batch) => batch.staged_reader(&path)?,
            None => None,
        };
        let file = if let Some(file) = staged {
            file
        } else {
            regular(&path)?;
            File::open(path)?
        };
        let mut bytes = Vec::new();
        let mut decoder = zstd::stream::Decoder::new(file)?;
        decoder.window_log_max(27)?;
        decoder.take(max as u64 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= max, "{kind} object exceeds size limit");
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
        if self.packed_object(kind, &id, limit(kind))?.is_some() {
            return Ok(id);
        }
        let path = self.path(kind, &id, true)?;
        if path.try_exists()? {
            self.read_object(kind, &id)?;
            if let Some(batch) = self.pending.lock().unwrap().as_mut() {
                batch.push(kind, path, None)?;
            }
            return Ok(id);
        }
        // Stage outside the shard. A terminated write never leaves a partial
        // object inside the enumerated object set.
        let mut file = self.temporary()?;
        if bytes.len() <= 1024 * 1024 {
            // Skip streaming buffer setup for small files.
            file.write_all(&zstd::bulk::compress(bytes, 3)?)?;
        } else {
            zstd::stream::copy_encode(bytes, file.as_file_mut(), 3)?;
        }
        if let Some(batch) = self.pending.lock().unwrap().as_mut() {
            batch.push(kind, path, Some(file))?;
            return Ok(id);
        }
        file.as_file().sync_all()?;
        match file.persist_noclobber(&path) {
            Ok(_) => (),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                self.read_object(kind, &id)?;
            }
            Err(e) => return Err(e.error.into()),
        }
        sync(path.parent().unwrap())?;
        Ok(id)
    }

    /// Maintain the original portable backup format even when a source
    /// blob shares a zstd frame with other files in a local pack.
    pub fn archive_object(&self, kind: &str, id: &str) -> Result<Option<Vec<u8>>> {
        validate_hash(id)?;
        self.packed_object(kind, id, limit(kind))?
            .map(|data| Ok(zstd::bulk::compress(&data, 3)?))
            .transpose()
    }

    pub fn put_blob(&self, bytes: &[u8]) -> Result<String> {
        self.put_object("blobs", bytes)
    }
    pub fn blob(&self, id: &str) -> Result<Vec<u8>> {
        self.read_object("blobs", id)
    }

    pub fn put_revision(&self, rev: &Revision) -> Result<String> {
        let links = || {
            self.check_links("revisions", rev.parents.iter())?;
            self.check_links("blobs", rev.tree.values().map(|e| &e.hash).chain(&rev.git))
        };
        // Encoding, validation and checking object references are independent.
        // Wait for both checks before publishing any snapshot data.
        let snapshot = if rev.tree.len() >= 2048 {
            std::thread::scope(|scope| -> Result<_> {
                let validation =
                    std::thread::Builder::new().spawn_scoped(scope, || validate_revision(rev))?;
                let references = std::thread::Builder::new().spawn_scoped(scope, links)?;
                self.write_tree(&rev.tree, || {
                    validation
                        .join()
                        .map_err(|_| anyhow::anyhow!("revision check failed"))??;
                    references
                        .join()
                        .map_err(|_| anyhow::anyhow!("link check failed"))?
                })
            })?
        } else {
            validate_revision(rev)?;
            links()?;
            self.write_tree(&rev.tree, || Ok(()))?
        };
        let header = Header {
            format: FORMAT,
            parents: rev.parents.clone(),
            author: rev.author.clone(),
            timestamp: rev.timestamp,
            message: rev.message.clone(),
            git: rev.git.clone(),
            snapshot,
        };
        self.put_object("revisions", &serde_json::to_vec(&header)?)
    }

    // Boundaries depend on paths rather than positions or file contents.
    // An edit changes one chunk. Adding or removing a file usually changes one
    // or two chunks without shifting the entire remainder of the manifest.
    fn write_tree(&self, tree: &Tree, checks: impl FnOnce() -> Result<()>) -> Result<Snapshot> {
        let verified = std::mem::take(&mut *self.verified_chunks.lock().unwrap());
        let mut checks = Some(checks);
        let mut deferred = Vec::new();
        let mut ids = Vec::new();
        let mut chunk = Vec::new();
        let mut total = 0;
        for (i, (path, entry)) in tree.iter().enumerate() {
            chunk.push((path, entry));
            if i + 1 == tree.len()
                || chunk.len() == CHUNK_ENTRIES
                || (chunk.len() >= 128 && blake3::hash(path.as_bytes()).as_bytes()[0] == 0)
            {
                let bytes = serde_json::to_vec(&chunk)?;
                total += bytes.len();
                ensure!(
                    bytes.len() <= CHUNK_BYTES && total <= MAX_METADATA && ids.len() < MAX_CHUNKS,
                    "snapshot exceeds metadata limits"
                );
                let digest = blake3::hash(&bytes).to_hex();
                if !verified.contains(digest.as_str()) {
                    // Bound the extra memory while checks run, even for an import.
                    if checks.is_some() && total <= CHUNK_BYTES {
                        deferred.push(bytes);
                    } else {
                        if let Some(wait) = checks.take() {
                            wait()?;
                        }
                        self.put_blob(&bytes)?;
                    }
                }
                ids.push(digest.to_string());
                chunk.clear();
            }
        }
        if let Some(wait) = checks {
            wait()?;
        }
        for bytes in deferred {
            self.put_blob(&bytes)?;
        }
        // Confirm that every reused chunk still has storage before
        // publishing a reference, just as we do for unchanged file IDs.
        self.check_links("blobs", ids.iter().filter(|id| verified.contains(*id)))?;
        Ok(match ids.len() {
            0 => Snapshot::Empty,
            1 => Snapshot::Single(ids.pop().unwrap()),
            _ => Snapshot::Index(self.put_blob(&serde_json::to_vec(&ids)?)?),
        })
    }

    fn read_tree(&self, snapshot: Snapshot) -> Result<Tree> {
        let ids = match snapshot {
            Snapshot::Empty => return Ok(Tree::new()),
            Snapshot::Single(id) => vec![id],
            Snapshot::Index(id) => {
                let ids: Vec<String> =
                    serde_json::from_slice(&self.read_snapshot(&id, INDEX_BYTES)?)?;
                ensure!(
                    (2..=MAX_CHUNKS).contains(&ids.len()),
                    "invalid snapshot chunk count"
                );
                ids
            }
        };
        // Independent chunks can be decoded in parallel. Charge against
        // one shared limit *before* allocating entries, even for a corrupt
        // index. Group contiguous slices to preserve global path order.
        let used = AtomicUsize::new(0);
        let decode = |group: &[String]| -> Result<Vec<(String, Entry)>> {
            let mut entries = Vec::new();
            for id in group {
                let remaining = MAX_METADATA.saturating_sub(used.load(Ordering::Relaxed));
                let bytes = self.read_snapshot(id, CHUNK_BYTES.min(remaining))?;
                ensure!(
                    used.fetch_add(bytes.len(), Ordering::Relaxed) + bytes.len() <= MAX_METADATA,
                    "snapshot exceeds metadata limits"
                );
                let chunk: Vec<(String, Entry)> = serde_json::from_slice(&bytes)?;
                ensure!(
                    (1..=CHUNK_ENTRIES).contains(&chunk.len()),
                    "invalid snapshot chunk"
                );
                for (path, entry) in &chunk {
                    validate_entry(path, entry)?;
                }
                entries.extend(chunk);
            }
            Ok(entries)
        };
        let entries = if ids.len() < 8 {
            decode(&ids)?
        } else {
            std::thread::scope(|scope| -> Result<_> {
                let mut groups = ids.chunks(ids.len().div_ceil(4));
                let first = groups.next().unwrap();
                let jobs: Vec<_> = groups
                    .map(|group| scope.spawn(move || decode(group)))
                    .collect();
                let mut entries = decode(first)?;
                for job in jobs {
                    entries.extend(
                        job.join()
                            .map_err(|_| anyhow::anyhow!("snapshot reader failed"))??,
                    );
                }
                Ok(entries)
            })?
        };
        // Reject duplicates before the map can silently coalesce them.
        // Bulk construction avoids one tree traversal per sorted path.
        ensure!(
            entries.windows(2).all(|pair| pair[0].0 < pair[1].0),
            "duplicate or out-of-order snapshot path"
        );
        let tree = entries.into_iter().collect();
        // Entry validation is parallel, but a file and a descendant can
        // appear in different chunks. Check their relationship globally.
        validate_structure(&tree)?;
        *self.verified_chunks.lock().unwrap() = ids.into_iter().collect();
        Ok(tree)
    }

    fn header(&self, id: &str) -> Result<(Revision, Snapshot)> {
        let h: Header = serde_json::from_slice(&self.read_object("revisions", id)?)?;
        ensure!(
            h.format == FORMAT,
            "unsupported local revision format {}",
            h.format
        );
        if let Snapshot::Single(id) | Snapshot::Index(id) = &h.snapshot {
            validate_hash(id)?;
        }
        let rev = Revision {
            parents: h.parents,
            author: h.author,
            timestamp: h.timestamp,
            message: h.message,
            git: h.git,
            tree: Tree::new(),
        };
        validate_revision(&rev)?;
        Ok((rev, h.snapshot))
    }

    /// Metadata only. The returned tree is empty, even when files are present.
    pub fn summary(&self, id: &str) -> Result<Revision> {
        Ok(self.header(id)?.0)
    }

    /// Verify the revision and all parts of its snapshot before returning it.
    pub fn revision(&self, id: &str) -> Result<Revision> {
        let (mut revision, snapshot) = self.header(id)?;
        revision.tree = self.read_tree(snapshot)?;
        Ok(revision)
    }

    pub fn operation(&self, id: &str) -> Result<Operation> {
        let op: Operation = serde_json::from_slice(&self.read_object("operations", id)?)?;
        ensure!(
            op.format == FORMAT,
            "unsupported local operation format {}",
            op.format
        );
        validate_state(&op.state)?;
        if let Some(previous) = &op.previous {
            validate_hash(previous)?;
        }
        Ok(op)
    }

    pub fn persist(&mut self, message: &str) -> Result<()> {
        ensure!(
            self.pending.get_mut().unwrap().is_none(),
            "another save is in progress"
        );
        self.publish(message)
    }

    fn publish(&mut self, message: &str) -> Result<()> {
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
            format: FORMAT,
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
        let mut temp = self.temporary()?;
        writeln!(temp, "{id}")?;
        if let Some(batch) = self.pending.get_mut().unwrap().as_mut() {
            batch.flush(Some(temp.as_file()))?;
        } else {
            temp.as_file().sync_all()?;
        }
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
        assert_eq!(db.objects("blobs")?.len(), 4); // 3 payloads + one manifest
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
    fn local_edit_reuses_unchanged_chunks_and_summary_skips_trees() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Store::init(dir.path())?;
        let mut original = db.revision(&db.state.branches["main"])?;
        let entry = Entry {
            hash: db.put_blob(b"before")?,
            mode: REGULAR,
        };
        original.tree = (0..4096)
            .map(|i| (format!("item-{i:05}"), entry.clone()))
            .collect();
        let first = db.put_revision(&original)?;
        let mut rev = original.clone();
        rev.parents = vec![first.clone()];
        rev.tree.get_mut("item-01000").unwrap().hash = db.put_blob(b"after")?;
        let before = db.objects("blobs")?.len();
        let second = db.put_revision(&rev)?;
        // One changed chunk and a new index. The remaining chunks are shared.
        assert_eq!(db.objects("blobs")?.len(), before + 2);
        assert_eq!(db.revision(&first)?, original);
        assert_eq!(db.revision(&second)?, rev);
        let Snapshot::Index(index) = db.header(&second)?.1 else {
            panic!("expected chunked snapshot");
        };
        let index_path = db.path("blobs", &index, false)?;
        fs::write(index_path, b"damaged")?;
        assert!(db.revision(&second).is_err());
        rev.tree.clear();
        assert_eq!(db.summary(&second)?, rev);
        assert_eq!(db.revision(&first)?, original);
        Ok(())
    }

    #[test]
    fn failed_parallel_checks_do_not_publish_snapshot_chunks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Store::init(dir.path())?;
        let mut rev = db.revision(&db.state.branches["main"])?;
        let entry = Entry {
            hash: db.put_blob(b"data")?,
            mode: REGULAR,
        };
        rev.tree = (0..4096)
            .map(|i| (format!("item-{i:05}"), entry.clone()))
            .collect();
        let seed = db.put_revision(&rev)?;
        let before = db.objects("blobs")?;
        for missing in [false, true] {
            let mut changed = db.revision(&seed)?;
            if missing {
                changed.tree.get_mut("item-00001").unwrap().hash = "f".repeat(64);
            } else {
                changed.tree.insert("../bad".into(), entry.clone());
            }
            assert!(db.put_revision(&changed).is_err());
            assert_eq!(db.objects("blobs")?, before);
        }
        assert_eq!(db.revision(&seed)?, rev);
        Ok(())
    }

    #[test]
    fn parallel_snapshot_reads_reject_interleaved_and_missing_chunks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Store::init(dir.path())?;
        let entry = Entry {
            hash: db.put_blob(b"content")?,
            mode: REGULAR,
        };
        let tree: Tree = (0..9000)
            .map(|i| (format!("src/file-{i:05}"), entry.clone()))
            .collect();
        let Snapshot::Index(index) = db.write_tree(&tree, || Ok(()))? else {
            panic!("expected chunked snapshot");
        };
        assert_eq!(db.read_tree(Snapshot::Index(index.clone()))?, tree);
        let mut ids: Vec<String> = serde_json::from_slice(&db.blob(&index)?)?;
        assert!(ids.len() >= 9);
        // Even globally ordered chunks must reject a file masking a child
        // in another worker, or an invalid entry in any one chunk.
        let mut invalid = ids.clone();
        for (name, mode) in [("src", REGULAR), ("../escape", REGULAR), ("first", 0)] {
            let item = Entry {
                mode,
                hash: entry.hash.clone(),
            };
            invalid[0] = db.put_blob(&serde_json::to_vec(&[(name, item)])?)?;
            let malformed = db.put_blob(&serde_json::to_vec(&invalid)?)?;
            assert!(db.read_tree(Snapshot::Index(malformed)).is_err());
        }
        // Misorder entire groups to check the boundary between workers.
        let width = ids.len().div_ceil(4);
        ids.rotate_left(width);
        let bad = db.put_blob(&serde_json::to_vec(&ids)?)?;
        assert!(db.read_tree(Snapshot::Index(bad)).is_err());
        // A cached ID alone must never let a save publish a missing chunk.
        fs::remove_file(db.path("blobs", &ids[0], false)?)?;
        assert!(db.write_tree(&tree, || Ok(())).is_err());
        assert!(db.read_tree(Snapshot::Index(index)).is_err());
        Ok(())
    }

    #[test]
    fn malformed_chunk_indexes_fail_without_recursing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Store::init(dir.path())?;
        let entry = Entry {
            hash: db.put_blob(b"valid")?,
            mode: REGULAR,
        };
        let chunk = db.put_blob(&serde_json::to_vec(&[("path", entry)])?)?;
        let repeated = db.put_blob(&serde_json::to_vec(&[&chunk, &chunk])?)?;
        assert!(db.read_tree(Snapshot::Index(repeated.clone())).is_err());
        let nested = db.put_blob(&serde_json::to_vec(&[&repeated, &repeated])?)?;
        assert!(db.read_tree(Snapshot::Index(nested)).is_err());
        assert!(db.read_tree(Snapshot::Index(db.put_blob(b"[]")?)).is_err());
        Ok(())
    }

    #[test]
    fn duplicate_concurrent_uploads_converge() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = Store::init(dir.path())?;
        std::thread::scope(|scope| {
            for _ in 0..12 {
                scope.spawn(|| db.put_blob(b"same").unwrap());
            }
        });
        assert_eq!(db.objects("blobs")?.len(), 1);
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
        let nonadjacent = Tree::from([
            ("a".into(), item.clone()),
            ("a-".into(), item.clone()),
            ("a/b".into(), item.clone()),
        ]);
        assert!(validate_tree(&nonadjacent).is_err());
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
