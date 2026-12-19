//! Materialization for the local object store. The caller holds the checkout
//! lock. Work only on regular files and link text, never through a symlink.
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    str,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use flow_core::{validate_path, MAX_BLOB_BYTES, MAX_PATH_BYTES};
use flow_local::{validate_tree, Entry, Store, Tree, EXECUTABLE, REGULAR, SYMLINK};
use tempfile::TempDir;

type Links = BTreeMap<String, String>;

fn valid(path: &str) -> Result<()> {
    validate_path(path)
        .map_err(anyhow::Error::msg)
        .with_context(|| format!("invalid working path {path:?}"))
}

/// Validate the stored text even for a dangling link, without opening its target.
pub fn validate_link(path: &str, bytes: &[u8]) -> Result<()> {
    valid(path)?;
    ensure!(path != ".flowignore", ".flowignore must be a regular file");
    let target = str::from_utf8(bytes).context("non-UTF-8 link target")?;
    ensure!(
        !target.is_empty() && !target.starts_with('/') && target.len() <= MAX_PATH_BYTES,
        "unsafe symlink at {path}. Use a relative target inside the project."
    );
    let mut depth = path.matches('/').count();
    for part in target.split('/') {
        match part {
            "" | "." => (),
            ".." => {
                depth = depth
                    .checked_sub(1)
                    .with_context(|| format!("symlink {path} escapes the checkout"))?
            }
            _ => {
                valid(part)?;
                depth += 1;
            }
        }
    }
    Ok(())
}

/// Check the *resulting* link graph. Two independently relative links can
/// together escape (e.g. d/l -> .. and x -> d/l/../outside). Reject any
/// dependency on a hidden local symlink that is absent from the new tree.
fn check_links(root: Option<&Path>, old: &Tree, links: &Links) -> Result<()> {
    for (path, target) in links {
        let mut stack: Vec<_> = path.split('/').collect();
        stack.pop();
        let mut steps: VecDeque<_> = target.split('/').collect();
        let mut expansions = 0;
        let mut virtual_dir =
            path.match_indices('/')
                .enumerate()
                .find_map(|(index, (offset, _))| {
                    old.contains_key(&path[..offset]).then_some(index + 1)
                });
        while let Some(part) = steps.pop_front() {
            match part {
                "" | "." => (),
                ".." => {
                    ensure!(stack.pop().is_some(), "symlink {path} escapes the checkout");
                    if virtual_dir.is_some_and(|d| stack.len() < d) {
                        virtual_dir = None;
                    }
                }
                name => {
                    stack.push(name);
                    let prefix = stack.join("/");
                    if let Some(next) = links.get(&prefix) {
                        expansions += 1;
                        ensure!(expansions < 40, "symlink cycle or too many hops at {path}");
                        stack.pop();
                        for component in next.split('/').rev() {
                            steps.push_front(component);
                        }
                    } else if old.contains_key(&prefix) {
                        // A tracked file/link being replaced by a directory.
                        // Never inspect paths through the previous node.
                        virtual_dir.get_or_insert(stack.len());
                    } else if virtual_dir.is_none() {
                        ensure!(
                            !root.is_some_and(|r| r.join(&prefix).is_symlink()),
                            "symlink {path} would traverse local symlink {prefix}"
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// Validate a prospective snapshot independently of the current working copy.
/// In particular a merge of two safe trees can introduce an unsafe link chain.
pub fn check_snapshot(store: &Store, tree: &Tree) -> Result<()> {
    validate_tree(tree)?;
    let mut links = Links::new();
    for (path, entry) in tree {
        if entry.mode == SYMLINK {
            let bytes = store.blob(&entry.hash)?;
            validate_link(path, &bytes)?;
            links.insert(path.clone(), String::from_utf8(bytes)?);
        }
    }
    check_links(None, &Tree::new(), &links)
}

#[cfg(unix)]
fn executable(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn executable(_: &fs::Metadata) -> bool {
    false
}

fn mode(metadata: &fs::Metadata, path: &str) -> Result<u32> {
    if metadata.is_symlink() {
        return Ok(SYMLINK);
    }
    ensure!(metadata.is_file(), "unsupported file type at {path}");
    Ok(if executable(metadata) {
        EXECUTABLE
    } else {
        REGULAR
    })
}

fn limited_file(file: &Path, size: u64) -> Result<impl Read> {
    ensure!(
        size <= MAX_BLOB_BYTES as u64,
        "{} exceeds 128 MiB. Move it or ignore it if untracked.",
        file.display()
    );
    // Enumeration and open are separate operations. A leaf replaced with a
    // symlink or FIFO in between must neither redirect nor block the reader.
    #[cfg(target_os = "linux")]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        let flags =
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
        let handle = File::from(open(file, flags, Mode::empty())?);
        ensure!(
            handle.metadata()?.is_file(),
            "expected a regular file at {}",
            file.display()
        );
        handle
    };
    #[cfg(not(target_os = "linux"))]
    let file = File::open(file)?;
    Ok(file.take(MAX_BLOB_BYTES as u64 + 1))
}

fn content(file: &Path, path: &str, kind: u32, size: u64) -> Result<Vec<u8>> {
    if kind == SYMLINK {
        let target = fs::read_link(file)?;
        let bytes = target.to_str().context("non-UTF-8 link target")?.as_bytes();
        validate_link(path, bytes)?;
        return Ok(bytes.to_vec());
    }
    let mut source = limited_file(file, size)?;
    let mut bytes = Vec::with_capacity(size as usize + 1);
    source.read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BLOB_BYTES, "{path} exceeds 128 MiB");
    Ok(bytes)
}

// A parent directory may have changed during enumeration. Do not follow
// a replacement symlink when opening a cache miss or producing a diff.
pub(super) fn checked_path(root: &Path, path: &str) -> Result<PathBuf> {
    valid(path)?;
    let mut file = root.to_path_buf();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        file.push(part);
        if parts.peek().is_some() {
            ensure!(
                fs::symlink_metadata(&file)?.is_dir(),
                "unsafe parent of {path}"
            );
        }
    }
    Ok(file)
}

fn locate(root: &Path, path: &str) -> Result<(PathBuf, fs::Metadata)> {
    let file = checked_path(root, path)?;
    let metadata = fs::symlink_metadata(&file)?;
    Ok((file, metadata))
}

pub fn read(root: &Path, path: &str) -> Result<Vec<u8>> {
    let (file, metadata) = locate(root, path)?;
    content(&file, path, mode(&metadata, path)?, metadata.len())
}

pub(super) fn read_ignore(root: &Path) -> Result<Option<Vec<u8>>> {
    let file = root.join(".flowignore");
    ensure!(!file.is_symlink(), ".flowignore must be a regular file");
    file.try_exists()?
        .then(|| read(root, ".flowignore"))
        .transpose()
}

pub(super) fn ignore_rules(bytes: Option<&[u8]>) -> Result<HashSet<String>> {
    let mut rules = HashSet::new();
    for line in str::from_utf8(bytes.unwrap_or_default())?
        .lines()
        .map(str::trim)
    {
        let rule = line.strip_suffix('/').unwrap_or(line);
        if rule.is_empty() || rule.starts_with('#') || rule == ".git" {
            continue;
        }
        valid(rule).context("use literal project-relative paths in .flowignore")?;
        rules.insert(rule.to_string());
    }
    Ok(rules)
}

pub(super) fn ignored(path: &str, name: &str, rules: &HashSet<String>) -> bool {
    path != ".flowignore"
        && (name == ".env"
            || (name.starts_with(".env.") && name != ".env.example")
            || rules.contains(path))
}

pub(super) fn tracked_below(path: &str, tracked: &Tree) -> bool {
    let prefix = format!("{path}/");
    tracked
        .range(prefix.clone()..)
        .next()
        .is_some_and(|(key, _)| key.starts_with(&prefix))
}

// Bound pending memory and defer only *new* objects. Most incremental
// saves do not pay for worker startup. A single large blob stays serial.
pub(super) const BATCH_BYTES: usize = 32 * 1024 * 1024;
#[derive(Default)]
struct Batch {
    blobs: Vec<(String, Vec<u8>)>,
    bytes: usize,
}

impl Batch {
    fn push(&mut self, store: &Store, id: &str, bytes: Vec<u8>) -> Result<()> {
        if self.bytes + bytes.len() > BATCH_BYTES || self.blobs.len() >= 16_384 {
            self.flush(store)?;
        }
        if bytes.len() > BATCH_BYTES {
            ensure!(store.put_blob(&bytes)? == id, "blob hash mismatch");
        } else {
            self.bytes += bytes.len();
            self.blobs.push((id.into(), bytes));
        }
        Ok(())
    }

    fn flush(&mut self, store: &Store) -> Result<()> {
        // A bulk save writes new data directly into a verified pack. Keep
        // small edits loose to avoid rewriting earlier frames on every save.
        if self.blobs.len() >= 256 {
            store.put_blobs(self.blobs.drain(..).map(Ok))?;
            self.bytes = 0;
            return Ok(());
        }
        let next = AtomicUsize::new(0);
        let write = || -> Result<()> {
            while let Some((id, bytes)) = self.blobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                ensure!(store.put_blob(bytes)? == *id, "blob hash mismatch");
            }
            Ok(())
        };
        if self.blobs.len() < 16 {
            write()?;
        } else {
            thread::scope(|scope| -> Result<()> {
                let workers: Vec<_> = (0..8).map(|_| scope.spawn(write)).collect();
                for worker in workers {
                    worker.join().map_err(|_| anyhow!("blob writer failed"))??;
                }
                Ok(())
            })?;
        }
        self.bytes = 0;
        self.blobs.clear();
        Ok(())
    }
}

// Disposable Linux index for status, diff and save. Each 32-byte record binds
// a verified clean file to its path, expected content ID and stat fields. No
// snapshot entries come from this file. A BLAKE3 checksum covers all records.
#[cfg(target_os = "linux")]
mod hints {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    pub const NAME: &str = "inspect-v1";
    type Key = [u8; 32];
    type Stamp = (i64, i64);

    pub struct Cache {
        dev: u64,
        cutoff: Stamp,
        prior: HashSet<Key>,
    }

    pub fn fields(meta: &fs::Metadata) -> [u64; 8] {
        [
            meta.dev(),
            meta.ino(),
            meta.size(),
            u64::from(meta.mode()),
            meta.mtime() as u64,
            meta.mtime_nsec() as u64,
            meta.ctime() as u64,
            meta.ctime_nsec() as u64,
        ]
    }

    fn load(path: &Path, len: u64, limit: usize) -> Option<HashSet<Key>> {
        if len < 32 || !len.is_multiple_of(32) || len > limit as u64 {
            return None;
        }
        let mut bytes = Vec::with_capacity(len as usize + 1);
        File::open(path)
            .ok()?
            .take(len + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() != len as usize {
            return None;
        }
        let (keys, digest) = bytes.split_at(bytes.len() - 32);
        if blake3::hash(keys).as_bytes() != digest {
            return None;
        }
        Some(keys.as_chunks::<32>().0.iter().copied().collect())
    }

    impl Cache {
        pub fn open(root: &Path, count: usize, save: bool) -> Option<Self> {
            // Bound input and memory use independently of cache file contents.
            if std::env::var_os("FLOW_NO_MONITOR").is_some()
                || count > 524288
                || (count == 0 && !save)
            {
                return None;
            }
            let dir = root.join(".flow");
            let head = fs::symlink_metadata(dir.join("HEAD")).ok()?;
            let path = dir.join(NAME);
            if !head.is_file() {
                return None;
            }
            let prior = match fs::symlink_metadata(&path) {
                Ok(m) if m.is_file() => {
                    load(&path, m.len(), 32 * (count.clamp(64, 524288) + 1)).unwrap_or_default()
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashSet::new(),
                _ => return None,
            };
            // A fresh local timestamp on save lets the next command reuse
            // files created after HEAD. Never cache or reuse a file from the
            // same filesystem clock tick. For inspection, use HEAD's ctime
            // or a conservative two-second margin for more recent restores.
            let marker = if save {
                tempfile::tempfile_in(&dir).and_then(|f| f.metadata()).ok()
            } else {
                None
            };
            let clock = marker.as_ref().unwrap_or(&head);
            let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
            let now = (now.as_secs() as i64, now.subsec_nanos() as i64);
            let stamp = (clock.ctime(), clock.ctime_nsec());
            if stamp > now || clock.dev() != head.dev() {
                return None;
            }
            Some(Self {
                dev: head.dev(),
                cutoff: stamp.max((now.0 - 2, now.1)),
                prior,
            })
        }

        pub fn warm(&self) -> bool {
            !self.prior.is_empty()
        }

        pub fn probe<'a>(
            &self,
            path: &str,
            meta: &fs::Metadata,
            tracked: &'a Tree,
        ) -> Option<(&'a Entry, Key)> {
            let expected = tracked.get(path)?;
            if expected.mode != mode(meta, path).ok()? {
                return None;
            }
            let key = self.key(path, meta, &expected.hash)?;
            self.prior.contains(&key).then_some((expected, key))
        }

        pub fn key(&self, path: &str, meta: &fs::Metadata, id: &str) -> Option<Key> {
            if !meta.is_file()
                || meta.dev() != self.dev
                || meta.size() > MAX_BLOB_BYTES as u64
                || (meta.ctime(), meta.ctime_nsec()) >= self.cutoff
                || (meta.mtime(), meta.mtime_nsec()) >= self.cutoff
            {
                return None;
            }
            let mut hash = blake3::Hasher::new();
            let stat = fields(meta).map(u64::to_le_bytes);
            hash.update(stat.as_flattened())
                .update(id.as_bytes())
                .update(path.as_bytes());
            Some(*hash.finalize().as_bytes())
        }

        pub fn finish(&self, store: &Store, keys: &[u8]) -> Result<()> {
            let dir = store.root.join(".flow");
            let mut tmp = store.temporary()?;
            tmp.write_all(keys)?;
            tmp.write_all(blake3::hash(keys).as_bytes())?;
            tmp.persist(dir.join(NAME))?;
            Ok(())
        }
    }
}

struct Walk<'a> {
    tracked: &'a Tree,
    rules: HashSet<String>,
    #[cfg(target_os = "linux")]
    cache: Option<hints::Cache>,
}

// Workers only probe metadata. A single consumer reads misses and submits
// bounded object batches, so parallelism never multiplies large-file memory.
#[derive(Default)]
struct Inventory {
    files: Vec<(String, Entry)>,
    pending: Vec<String>,
    #[cfg(target_os = "linux")]
    keys: Vec<[u8; 32]>,
}

impl Inventory {
    fn with_capacity(entries: usize) -> Self {
        Self {
            files: Vec::with_capacity(entries),
            pending: Vec::new(),
            #[cfg(target_os = "linux")]
            keys: Vec::with_capacity(entries),
        }
    }
}

impl Walk<'_> {
    fn visit(
        &self,
        item: &fs::DirEntry,
        prefix: &str,
        ignored_parent: bool,
        out: &mut Inventory,
    ) -> Result<()> {
        let name = item.file_name();
        let name = name.to_str().context("non-UTF-8 filename")?;
        if (prefix.is_empty() && name == ".flow") || name.eq_ignore_ascii_case(".git") {
            return Ok(());
        }
        let mut path = String::with_capacity(prefix.len() + name.len() + 1);
        path.push_str(prefix);
        path.push_str(name);
        let ignored = ignored_parent || ignored(&path, name, &self.rules);
        if item.file_type()?.is_dir() {
            if ignored && !tracked_below(&path, self.tracked) {
                return Ok(());
            }
            valid(&path)?;
            // The cached d_type may be stale after scheduling a subtree.
            ensure!(
                item.metadata()?.is_dir(),
                "{path} changed during directory scan"
            );
            path.push('/');
            for child in fs::read_dir(item.path()).with_context(|| format!("reading {path}"))? {
                self.visit(&child?, &path, ignored, out)?;
            }
            return Ok(());
        }
        // A tracked descendant warrants walking an ignored directory, but
        // never opts a file replacing that directory into a save.
        if ignored && !self.tracked.contains_key(&path) {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if let Some(cache) = self.cache.as_ref().filter(|c| c.warm()) {
            if let Some((entry, key)) = cache.probe(&path, &item.metadata()?, self.tracked) {
                // This path has already passed validation in the saved tree.
                out.files.push((path, entry.clone()));
                out.keys.push(key);
                return Ok(());
            }
        }
        out.pending.push(path);
        Ok(())
    }

    fn inventory(&self, root: &Path) -> Result<Inventory> {
        // Bound initial allocations even for very large or mostly deleted trees.
        let entries = self.tracked.len().min(65_536);
        let items = fs::read_dir(root)?;
        if entries < 512 {
            let mut out = Inventory::with_capacity(entries);
            for item in items {
                self.visit(&item?, "", false, &mut out)?;
            }
            return Ok(out);
        }

        // Dispatch independent top-level subtrees. The order of enumeration
        // does not affect snapshots, which are sorted by path at the end.
        let items = items.collect::<std::io::Result<Vec<_>>>()?;
        let next = AtomicUsize::new(0);
        thread::scope(|scope| -> Result<Inventory> {
            let run = |capacity| -> Result<Inventory> {
                let mut local = Inventory::with_capacity(capacity);
                while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                    self.visit(item, "", false, &mut local)?;
                }
                // The final tree builder can merge a handful of ordered runs.
                local.files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                Ok(local)
            };
            let threads = items.len().clamp(1, 4);
            let workers: Vec<_> = (1..threads)
                .map(|_| scope.spawn(move || run(entries.div_ceil(threads))))
                .collect();
            let mut out = run(entries)?;
            for job in workers {
                let mut part = job
                    .join()
                    .map_err(|_| anyhow!("file scan worker failed"))??;
                out.files.append(&mut part.files);
                out.pending.append(&mut part.pending);
                #[cfg(target_os = "linux")]
                out.keys.append(&mut part.keys);
            }
            Ok(out)
        })
    }
}

enum Purpose {
    VerifiedSave,
    Save,
    Verify,
    Inspect,
}

/// Checkout and all destructive preflight checks always read every byte.
/// Saving reuses only verified unchanged entries from the current snapshot.
pub fn scan(store: &Store, tracked: &Tree, save: bool) -> Result<Tree> {
    collect(
        store,
        tracked,
        if save { Purpose::Save } else { Purpose::Verify },
    )
}

pub fn verified_save(store: &Store, tracked: &Tree) -> Result<Tree> {
    collect(store, tracked, Purpose::VerifiedSave)
}

// A full read may have discovered an edit invisible to the timestamp index.
// Discard only the disposable index. A missing index forces new content reads.
pub fn discard_index(store: &Store) {
    #[cfg(target_os = "linux")]
    {
        let path = store.root.join(".flow").join(hints::NAME);
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
            let _ = fs::remove_file(path);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = store;
}

pub fn inspect(store: &Store, tracked: &Tree) -> Result<Tree> {
    collect(store, tracked, Purpose::Inspect)
}

// Shared handling of full-scan cache misses and monitored dirty files.
// Inspection never writes objects. Saving rechecks metadata before enqueueing
// bytes and deduplicates new content across the whole scan.
pub(super) struct Scanner<'a> {
    store: &'a Store,
    tracked: &'a Tree,
    save: bool,
    links: Links,
    batch: Batch,
    added: HashSet<String>,
}

impl<'a> Scanner<'a> {
    pub(super) fn new(store: &'a Store, tracked: &'a Tree, save: bool) -> Self {
        Self {
            store,
            tracked,
            save,
            links: Links::new(),
            batch: Batch::default(),
            added: HashSet::new(),
        }
    }

    pub(super) fn entry(
        &mut self,
        path: &str,
        file: &Path,
        metadata: &fs::Metadata,
    ) -> Result<Entry> {
        let mode = mode(metadata, path)?;
        let hash = if self.save || mode == SYMLINK || metadata.len() <= 65536 {
            let bytes = content(file, path, mode, metadata.len())?;
            #[cfg(target_os = "linux")]
            if self.save {
                ensure!(
                    hints::fields(metadata) == hints::fields(&fs::symlink_metadata(file)?),
                    "{path} changed while saving. Retry after the edit finishes."
                );
            }
            if mode == SYMLINK {
                self.links
                    .insert(path.to_owned(), String::from_utf8(bytes.clone())?);
            }
            let hash = blake3::hash(&bytes).to_hex().to_string();
            if self.save
                && self
                    .tracked
                    .get(path)
                    .is_none_or(|entry| entry.hash != hash)
                && self.added.insert(hash.clone())
            {
                self.batch.push(self.store, &hash, bytes)?;
            }
            hash
        } else {
            let mut hasher = blake3::Hasher::new();
            hasher.update_reader(limited_file(file, metadata.len())?)?;
            ensure!(
                hasher.count() <= MAX_BLOB_BYTES as u64,
                "{path} exceeds 128 MiB"
            );
            hasher.finalize().to_hex().to_string()
        };
        Ok(Entry { mode, hash })
    }

    pub(super) fn finish(mut self, files: &Tree) -> Result<()> {
        check_links(Some(&self.store.root), files, &self.links)?;
        self.batch.flush(self.store)
    }
}

fn collect(store: &Store, tracked: &Tree, purpose: Purpose) -> Result<Tree> {
    let save = matches!(purpose, Purpose::Save | Purpose::VerifiedSave);
    let walk = Walk {
        tracked,
        rules: ignore_rules(read_ignore(&store.root)?.as_deref())?,
        #[cfg(target_os = "linux")]
        cache: if matches!(purpose, Purpose::Verify | Purpose::VerifiedSave) {
            None
        } else {
            hints::Cache::open(&store.root, tracked.len(), save)
        },
    };
    let mut inventory = walk.inventory(&store.root)?;
    let mut scanner = Scanner::new(store, tracked, save);
    #[cfg(target_os = "linux")]
    let reused = inventory.keys.len();
    for path in inventory.pending {
        let (file, metadata) = locate(&store.root, &path)?;
        let entry = scanner.entry(&path, &file, &metadata)?;
        #[cfg(target_os = "linux")]
        if let Some(cache) = &walk.cache {
            if save || tracked.get(&path) == Some(&entry) {
                if let Some(key) = cache.key(&path, &metadata, &entry.hash) {
                    inventory.keys.push(key);
                }
            }
        }
        inventory.files.push((path, entry));
    }
    let files = inventory.files.into_iter().collect();
    scanner.finish(&files)?;
    #[cfg(target_os = "linux")]
    if let Some(cache) = walk.cache {
        if inventory.keys.len() > reused && files.len() <= 524288 {
            let _ = cache.finish(store, inventory.keys.as_flattened());
        }
    }
    Ok(files)
}

fn clean(store: &Store, old: &Tree) -> Result<()> {
    let actual = scan(store, old, false)?;
    if old == &actual {
        return Ok(());
    }
    if let Some(path) = actual
        .keys()
        .chain(old.keys())
        .find(|p| actual.get(*p) != old.get(*p))
    {
        bail!("unsaved local edits at {path}. Save or move them before switching or restoring.");
    }
    Ok(())
}

/// A directory may become a file only if removing its tracked descendants
/// leaves no local files, links or untracked subdirectories behind.
fn replaceable(root: &Path, path: &str, old: &Tree) -> Result<()> {
    ensure!(
        tracked_below(path, old),
        "move local directory {path} before checkout"
    );
    for child in fs::read_dir(root.join(path))? {
        let child = child?;
        let name = child
            .file_name()
            .into_string()
            .map_err(|_| anyhow!("non-UTF-8 filename"))?;
        let child_path = format!("{path}/{name}");
        if child.file_type()?.is_dir() {
            replaceable(root, &child_path, old)?;
        } else {
            ensure!(
                old.contains_key(&child_path),
                "move ignored file {child_path} before checkout"
            );
        }
    }
    Ok(())
}

fn destination(root: &Path, path: &str, old: &Tree) -> Result<()> {
    // Walk from the root to avoid touching an ignored symlink's destination.
    let mut prefix = String::new();
    for part in path.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part);
        if old.contains_key(&prefix) {
            // Old tracked files (including symlinks) will be moved aside.
            break;
        }
        match fs::symlink_metadata(root.join(&prefix)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
            Ok(metadata) => {
                ensure!(
                    metadata.is_dir(),
                    "move ignored file or link {prefix} before checkout"
                );
                if prefix == path {
                    replaceable(root, path, old)?;
                }
            }
        }
    }
    Ok(())
}

fn stage_file(file: &Path, mode: u32, bytes: &[u8]) -> Result<()> {
    fs::create_dir_all(file.parent().unwrap())?;
    #[cfg(unix)]
    if mode == SYMLINK {
        std::os::unix::fs::symlink(str::from_utf8(bytes)?, file)?;
        return Ok(());
    }
    #[cfg(not(unix))]
    ensure!(
        mode == REGULAR,
        "this platform requires Unix for executable files and symlinks"
    );
    let mut out = File::create_new(file)?;
    out.write_all(bytes)?;
    #[cfg(unix)]
    if mode == EXECUTABLE {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = out.metadata()?.permissions();
        let permissions = perms.mode();
        perms.set_mode(permissions | ((permissions & 0o444) >> 2));
        out.set_permissions(perms)?;
    }
    Ok(())
}

#[path = "checkout.rs"]
mod checkout;
pub use checkout::{resume, transition, Publication};

// Fresh imports and recovery destinations do not have an earlier active
// workspace to roll back to. Existing workspaces use transition instead.
pub fn checkout(store: &Store, old: &Tree, new: &Tree) -> Result<()> {
    let dir = TempDir::with_prefix_in("stage-", store.root.join(".flow"))?;
    install(store, old, new, dir.path(), || Ok(()))
}

fn install(
    store: &Store,
    old: &Tree,
    new: &Tree,
    dir: &Path,
    prepare: impl FnOnce() -> Result<()>,
) -> Result<()> {
    validate_tree(old)?;
    validate_tree(new)?;
    let changed: BTreeSet<_> = old
        .keys()
        .chain(new.keys())
        .filter(|p| old.get(*p) != new.get(*p))
        .collect();
    if changed.is_empty() {
        return clean(store, old);
    }
    let root = &store.root;
    let meta = root.join(".flow");
    ensure!(
        fs::symlink_metadata(&meta)?.is_dir(),
        "invalid .flow directory"
    );
    let stage = dir.join("stage");
    fs::create_dir(&stage)?;
    let mut links = Links::new();
    for (path, entry) in new {
        if entry.mode != SYMLINK && !changed.contains(path) {
            continue;
        }
        let bytes = store
            .blob(&entry.hash)
            .with_context(|| format!("loading {path}"))?;
        // Store::blob verifies the digest before returning any bytes.
        if entry.mode == SYMLINK {
            validate_link(path, &bytes)?;
            links.insert(path.clone(), str::from_utf8(&bytes)?.to_owned());
        }
        if changed.contains(path) {
            stage_file(&stage.join(path), entry.mode, &bytes)
                .with_context(|| format!("staging {path}. Use a case-sensitive filesystem."))?;
        }
    }

    // No working files have moved yet. Re-check after reading large objects.
    clean(store, old)?;
    check_links(Some(root), old, &links)?;
    for path in &changed {
        if new.contains_key(*path) {
            destination(root, path, old)?;
        }
    }

    let backup = dir.join("backup");
    fs::create_dir(&backup)?;
    prepare()?;
    for path in &changed {
        if let Some(entry) = old.get(*path) {
            let file = root.join(path);
            let original = backup.join(path);
            fs::create_dir_all(original.parent().unwrap())?;
            fs::rename(&file, &original)?;
            let metadata = fs::symlink_metadata(&original)?;
            let kind = mode(&metadata, path)?;
            ensure!(
                kind == entry.mode
                    && blake3::hash(&content(&original, path, kind, metadata.len())?)
                        .to_hex()
                        .as_str()
                        == entry.hash,
                "concurrent local edit at {path}"
            );
            for dir in file.ancestors().skip(1) {
                if dir == root || fs::remove_dir(dir).is_err() {
                    break;
                }
            }
        }
    }
    // Link even symlinks from staging, so rollback can identify the exact
    // directory entry we installed. A hard link never overwrites a new edit.
    for path in &changed {
        if new.contains_key(*path) {
            destination(root, path, &Tree::new())?;
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap())?;
            fs::hard_link(stage.join(path), file)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn project() -> (TempDir, Store) {
        let dir = tempdir().unwrap();
        let store = Store::init(dir.path()).unwrap();
        (dir, store)
    }

    fn entry(store: &Store, bytes: &[u8], mode: u32) -> Entry {
        Entry {
            hash: store.put_blob(bytes).unwrap(),
            mode,
        }
    }

    #[cfg(target_os = "linux")]
    fn warm_inspection() -> (TempDir, Store, Tree, std::path::PathBuf) {
        let (dir, mut store) = project();
        for i in 0..32 {
            fs::write(store.root.join(format!("f{i}")), b"before").unwrap();
        }
        let files = scan(&store, &Tree::new(), true).unwrap();
        let cache = store.root.join(".flow").join(hints::NAME);
        // Move HEAD onto a later filesystem clock tick.
        thread::sleep(std::time::Duration::from_millis(16));
        store.persist("record files").unwrap();
        assert_eq!(inspect(&store, &files).unwrap(), files);
        assert_eq!(fs::metadata(&cache).unwrap().len(), 33 * 32);
        (dir, store, files, cache)
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn first_save_primes_index_for_parallel_scan_without_status() {
        let (_dir, store) = project();
        for folder in 0..8 {
            let dir = store.root.join(format!("d{folder}"));
            fs::create_dir(&dir).unwrap();
            for file in 0..64 {
                fs::write(dir.join(format!("f{file}")), b"shared").unwrap();
            }
        }
        // All files were created after HEAD and before the save's marker.
        thread::sleep(std::time::Duration::from_millis(16));
        let saved = scan(&store, &Tree::new(), true).unwrap();
        assert_eq!(saved.len(), 512);
        let cache = hints::Cache::open(&store.root, saved.len(), true).unwrap();
        let walk = Walk {
            tracked: &saved,
            rules: HashSet::new(),
            cache: Some(cache),
        };
        let first = walk.inventory(&store.root).unwrap();
        assert_eq!(first.files.len(), saved.len());
        assert!(first.pending.is_empty());
        fs::write(store.root.join("d4/f31"), b"edited").unwrap();
        fs::remove_file(store.root.join("d1/f63")).unwrap();
        let next = walk.inventory(&store.root).unwrap();
        assert_eq!(next.files.len(), 510);
        assert_eq!(next.pending, ["d4/f31"]);
        let changed = scan(&store, &saved, true).unwrap();
        assert_eq!(changed, scan(&store, &saved, false).unwrap());
        assert_eq!(store.blob(&changed["d4/f31"].hash).unwrap(), b"edited");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn regular_file_open_refuses_replacement_links_and_pipes() {
        use rustix::fs::{mkfifoat, Mode, CWD};
        let (dir, store) = project();
        let path = dir.path().join("item");
        fs::write(&path, "plain file").unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(store.root.join(".flow/HEAD"), &path).unwrap();
        assert!(limited_file(&path, metadata.len()).is_err());
        fs::remove_file(&path).unwrap();
        mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR).unwrap();
        // Keep the test bounded even if an implementation omits O_NONBLOCK.
        let _peer = File::options().read(true).write(true).open(&path).unwrap();
        assert!(limited_file(&path, metadata.len()).is_err());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn stale_directory_type_cannot_traverse_a_replacement_link() {
        let (_dir, store) = project();
        let folder = store.root.join("folder");
        fs::create_dir(&folder).unwrap();
        let item = fs::read_dir(&store.root)
            .unwrap()
            .map(Result::unwrap)
            .find(|d| d.file_name() == "folder")
            .unwrap();
        assert!(item.file_type().unwrap().is_dir());
        fs::remove_dir(&folder).unwrap();
        let outside = tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), &folder).unwrap();
        let walk = Walk {
            tracked: &Tree::new(),
            rules: HashSet::new(),
            cache: None,
        };
        let mut inventory = Inventory::default();
        // Some filesystems refresh d_type and classify this as a new link.
        let result = walk.visit(&item, "", false, &mut inventory);
        assert!(result.is_err() || inventory.pending == ["folder"]);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn inspection_detects_same_size_edits_and_replacements_with_reset_mtime() {
        use std::os::unix::fs::MetadataExt;
        let (_dir, store, tracked, cache) = warm_inspection();
        let inode = fs::metadata(&cache).unwrap().ino();
        assert_eq!(inspect(&store, &tracked).unwrap(), tracked);
        assert_eq!(fs::metadata(&cache).unwrap().ino(), inode);

        for name in ["f0", "f1"] {
            let path = store.root.join(name);
            let before = fs::metadata(&path).unwrap();
            if name == "f0" {
                fs::write(&path, b"edited").unwrap();
            } else {
                let mut other = tempfile::NamedTempFile::new_in(&store.root).unwrap();
                other.write_all(b"edited").unwrap();
                other.persist(&path).unwrap();
            }
            let file = File::open(&path).unwrap();
            file.set_modified(before.modified().unwrap()).unwrap();
            let after = file.metadata().unwrap();
            assert_eq!(before.modified().unwrap(), after.modified().unwrap());
            assert_eq!(before.ino() == after.ino(), name == "f0");
        }
        let files = inspect(&store, &tracked).unwrap();
        assert_eq!(files, scan(&store, &tracked, false).unwrap());
        assert_ne!(files["f0"], tracked["f0"]);
        assert_ne!(files["f1"], tracked["f1"]);
        assert_eq!(scan(&store, &tracked, true).unwrap(), files);
        assert!(checkout(&store, &tracked, &Tree::new()).is_err());
        assert_eq!(read(&store.root, "f0").unwrap(), b"edited");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn inspection_discards_corruption_and_never_writes_through_cache_links() {
        let (_dir, store, tracked, cache) = warm_inspection();
        let original = fs::read(&cache).unwrap();
        let mut broken = original.clone();
        broken[0] ^= 1;
        for invalid in [&broken[..], &original[..9]] {
            fs::write(&cache, invalid).unwrap();
            assert_eq!(inspect(&store, &tracked).unwrap(), tracked);
            let repaired = fs::read(&cache).unwrap();
            assert_eq!(repaired.len(), original.len());
            let (keys, check) = repaired.split_at(repaired.len() - 32);
            assert_eq!(blake3::hash(keys).as_bytes(), check);
        }
        let outside = tempfile::NamedTempFile::new().unwrap();
        fs::remove_file(&cache).unwrap();
        std::os::unix::fs::symlink(outside.path(), &cache).unwrap();
        assert_eq!(inspect(&store, &tracked).unwrap(), tracked);
        assert!(cache.is_symlink());
        assert_eq!(outside.as_file().metadata().unwrap().len(), 0);
    }

    #[test]
    fn batch_save_persists_distinct_small_files_and_serial_large_file() {
        let (_dir, store) = project();
        for i in 0..66 {
            fs::write(
                store.root.join(format!("file{i}")),
                format!("entry-{}", i % 33),
            )
            .unwrap();
        }
        fs::write(store.root.join("large"), vec![42; BATCH_BYTES + 1]).unwrap();
        let tree = scan(&store, &Tree::new(), true).unwrap();
        assert_eq!(scan(&store, &tree, false).unwrap(), tree);
        for (path, entry) in &tree {
            assert_eq!(
                store.blob(&entry.hash).unwrap(),
                read(&store.root, path).unwrap()
            );
        }
    }

    #[test]
    fn status_is_read_only_and_save_records_only_managed_files() {
        let (_dir, store) = project();
        for path in [".git", "build", "builder"] {
            fs::create_dir(store.root.join(path)).unwrap();
        }
        fs::write(store.root.join(".flowignore"), "# local products\nbuild/\n").unwrap();
        for path in [
            ".git/config",
            "build/result",
            "builder/readme",
            ".env",
            ".env.prod",
            ".env.example",
        ] {
            fs::write(store.root.join(path), path).unwrap();
        }
        let status = scan(&store, &Tree::new(), false).unwrap();
        assert_eq!(
            status.keys().map(String::as_str).collect::<Vec<_>>(),
            [".env.example", ".flowignore", "builder/readme"]
        );
        assert!(store.blob(&status["builder/readme"].hash).is_err());
        assert_eq!(scan(&store, &Tree::new(), true).unwrap(), status);
        assert_eq!(
            store.blob(&status["builder/readme"].hash).unwrap(),
            b"builder/readme"
        );
        fs::write(store.root.join(".flowignore"), "build\nbuilder/\n").unwrap();
        assert!(scan(&store, &status, false)
            .unwrap()
            .contains_key("builder/readme"));
        fs::remove_file(store.root.join("builder/readme")).unwrap();
        assert!(!scan(&store, &status, false)
            .unwrap()
            .contains_key("builder/readme"));
        fs::remove_dir(store.root.join("builder")).unwrap();
        fs::write(store.root.join("builder"), b"ignored").unwrap();
        let saved = scan(&store, &status, true).unwrap();
        assert!(!saved.contains_key("builder"));
        assert!(!saved.contains_key("builder/readme"));
        let ignored_id = blake3::hash(b"ignored").to_hex();
        assert!(store.blob(&ignored_id).is_err());
    }

    #[test]
    fn managed_deletions_and_file_directory_replacements_preserve_unrelated_data() {
        let (_dir, store) = project();
        let a = Tree::from([
            ("src".into(), entry(&store, b"file", REGULAR)),
            ("gone".into(), entry(&store, b"binary\0\xff", REGULAR)),
        ]);
        let b = Tree::from([("src/main".into(), entry(&store, b"", REGULAR))]);
        fs::write(store.root.join(".env"), b"local").unwrap();
        checkout(&store, &Tree::new(), &a).unwrap();
        checkout(&store, &a, &b).unwrap();
        assert_eq!(scan(&store, &b, false).unwrap(), b);
        assert!(!store.root.join("gone").exists());
        checkout(&store, &b, &a).unwrap();
        assert_eq!(scan(&store, &a, false).unwrap(), a);
        assert_eq!(read(&store.root, ".env").unwrap(), b"local");
    }

    #[test]
    fn ignored_files_and_directories_block_collisions_before_change() {
        let (_dir, store) = project();
        let file = entry(&store, b"original", REGULAR);
        let old = Tree::from([
            ("a".into(), file.clone()),
            ("src/child".into(), file.clone()),
        ]);
        checkout(&store, &Tree::new(), &old).unwrap();
        fs::write(store.root.join("src/.env"), b"secret").unwrap();
        for path in ["src/.env", "src", "src/.env/config"] {
            let new = Tree::from([(path.into(), file.clone())]);
            assert!(checkout(&store, &old, &new).is_err());
            assert_eq!(scan(&store, &old, false).unwrap(), old);
            assert_eq!(read(&store.root, "src/.env").unwrap(), b"secret");
        }
    }

    #[test]
    fn dirty_work_or_missing_blobs_cannot_partially_replace_clean_files() {
        let (_dir, store) = project();
        let old = Tree::from([("work".into(), entry(&store, b"original", REGULAR))]);
        checkout(&store, &Tree::new(), &old).unwrap();
        let new = Tree::from([(
            "new".into(),
            Entry {
                hash: "f".repeat(64),
                mode: REGULAR,
            },
        )]);
        assert!(checkout(&store, &old, &new).is_err());
        assert_eq!(read(&store.root, "work").unwrap(), b"original");
        fs::write(store.root.join("extra"), b"new").unwrap();
        assert!(checkout(&store, &old, &Tree::new()).is_err());
        fs::remove_file(store.root.join("extra")).unwrap();
        fs::write(store.root.join("work"), b"changed").unwrap();
        assert!(checkout(&store, &old, &Tree::new()).is_err());
        assert_eq!(read(&store.root, "work").unwrap(), b"changed");
    }

    #[test]
    fn invalid_link_targets_fail_without_reading_them() {
        for target in [
            "",
            "/outside",
            "../../outside",
            "..//../secret",
            "../.git/config",
            "../.FLOW/state",
            "C:/absolute",
            "..\\outside",
        ] {
            assert!(
                validate_link("dir/x", target.as_bytes()).is_err(),
                "{target}"
            );
        }
        assert!(validate_link("dir/x", b"../inside").is_ok());
        assert!(validate_link(".flowignore", b"inside").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn executable_files_and_link_text_round_trip() {
        let (_dir, store) = project();
        let tree = Tree::from([
            ("run".into(), entry(&store, b"#!/bin/sh", EXECUTABLE)),
            ("sub/run".into(), entry(&store, b"../run", SYMLINK)),
        ]);
        checkout(&store, &Tree::new(), &tree).unwrap();
        assert_eq!(scan(&store, &tree, true).unwrap(), tree);
        assert_eq!(read(&store.root, "sub/run").unwrap(), b"../run");
        let plain = Tree::from([("run".into(), entry(&store, b"#!/bin/sh", REGULAR))]);
        checkout(&store, &tree, &plain).unwrap();
        assert_eq!(scan(&store, &plain, false).unwrap(), plain);
    }

    #[cfg(unix)]
    #[test]
    fn links_cannot_escape_through_other_links_or_ignored_paths() {
        let (_dir, store) = project();
        let tree = Tree::from([
            ("d/link".into(), entry(&store, b"..", SYMLINK)),
            ("x".into(), entry(&store, b"d/link/../outside", SYMLINK)),
        ]);
        assert!(check_snapshot(&store, &tree).is_err());
        assert!(checkout(&store, &Tree::new(), &tree).is_err());
        assert!(!store.root.join("d").exists());
        let outside = tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), store.root.join(".env")).unwrap();
        fs::write(outside.path().join("file"), b"protected").unwrap();
        assert!(read(&store.root, ".env/file").is_err());
        for (path, kind) in [(".env/file", REGULAR), ("shortcut", SYMLINK)] {
            let injection = Tree::from([(path.into(), entry(&store, b".env/file", kind))]);
            // Untracked files should affect local materialization only.
            assert!(check_snapshot(&store, &injection).is_ok());
            assert!(checkout(&store, &Tree::new(), &injection).is_err());
        }
        assert_eq!(fs::read(outside.path().join("file")).unwrap(), b"protected");
    }
}
