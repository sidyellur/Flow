//! A pack is a sequence of independent zstd frames, a flat binary index,
//! then its u64 length and an eight-byte type and version signature. The
//! filename checksums the index with BLAKE3. Each block record contains
//! compressed length, object count, compressed digest and (object ID, length)
//! pairs in payload order. Integers
//! are little-endian u32 except the footer length. Offsets are cumulative.
//! A single durable rename publishes both the payload and its index.

use super::*;
use blake3::Hash;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{Seek, SeekFrom},
    sync::Mutex,
};

// Only these constants are used to form paths. Blobs keep their original
// location and format. Different signatures catch misplaced pack files.
#[derive(Clone, Copy)]
struct Kind {
    name: &'static str,
    dir: &'static str,
    magic: &'static [u8; 8],
    slot: usize,
}

const BLOBS: Kind = Kind {
    name: "blobs",
    dir: "packs",
    magic: b"FLOWPK01",
    slot: 0,
};
const KINDS: [Kind; 3] = [
    BLOBS,
    Kind {
        name: "revisions",
        dir: "revisions-packs",
        magic: b"FLOWRV01",
        slot: 1,
    },
    Kind {
        name: "operations",
        dir: "operations-packs",
        magic: b"FLOWOP01",
        slot: 2,
    },
];

fn kind(name: &str) -> Result<Kind> {
    KINDS
        .into_iter()
        .find(|k| k.name == name)
        .context("unknown object kind")
}

const BLOCK: usize = 256 * 1024;
const CACHE_BLOCKS: usize = 32;
const BLOCK_HEADER: usize = 40;
const RECORD: usize = 36;
const MAX_INDEX: usize = 128 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Packs {
    catalogs: [Mutex<Option<Catalog>>; KINDS.len()],
    writer: Mutex<()>,
}

struct Block {
    file: usize,
    offset: u64,
    size: usize,
    raw: usize,
    digest: Hash,
}

impl Block {
    fn decode(&self, file: &mut File) -> Result<Vec<u8>> {
        file.seek(SeekFrom::Start(self.offset))?;
        let mut compressed = vec![0; self.size];
        file.read_exact(&mut compressed)?;
        ensure!(
            blake3::hash(&compressed) == self.digest,
            "corrupt pack block"
        );
        let data = zstd::bulk::decompress(&compressed, self.raw)?;
        ensure!(data.len() == self.raw, "wrong decompressed pack block size");
        Ok(data)
    }
}

#[derive(Clone, Copy)]
struct Location {
    block: usize,
    start: u32,
    end: u32,
}

struct Source {
    path: PathBuf,
    len: u64,
    modified: SystemTime,
}

impl Source {
    fn check(&self) -> Result<()> {
        let dir = self.path.parent().unwrap();
        directory(dir.parent().unwrap())?;
        directory(dir)?;
        let metadata = fs::symlink_metadata(&self.path)?;
        ensure!(
            metadata.is_file()
                && metadata.len() == self.len
                && metadata.modified()? == self.modified,
            "pack changed while repository was open"
        );
        Ok(())
    }
}

#[derive(Default)]
struct Catalog {
    files: Vec<Source>,
    blocks: Vec<Block>,
    entries: HashMap<Hash, Location>,
    cache: VecDeque<(usize, Vec<u8>)>,
}

fn number(bytes: &[u8]) -> usize {
    u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize
}

impl Catalog {
    fn load(meta: &Path, kind: Kind, verify: bool) -> Result<Self> {
        directory(meta)?;
        let mut result = Self::default();
        let dir = meta.join(kind.dir);
        match fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(result),
            Err(e) => return Err(e.into()),
            Ok(m) => ensure!(m.is_dir(), "invalid packs directory"),
        }
        // Preserve block order across repeated backups and repacks.
        let mut files = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
        files.sort_unstable_by_key(|file| file.file_name());
        for item in files {
            let name = item.file_name();
            let id = name
                .to_str()
                .and_then(|s| s.strip_suffix(".pack"))
                .context("invalid pack name")?;
            validate_hash(id)?;
            result
                .add(&item.path(), kind, Hash::from_hex(id)?, verify)
                .with_context(|| format!("invalid pack {id}"))?;
        }
        Ok(result)
    }

    fn add(&mut self, path: &Path, kind: Kind, digest: Hash, verify: bool) -> Result<()> {
        regular(path)?;
        let mut file = File::open(path)?;
        let metadata = file.metadata()?;
        let len = metadata.len();
        let mut footer = [0; 16];
        file.seek(SeekFrom::End(-16))?;
        file.read_exact(&mut footer)?;
        ensure!(&footer[8..] == kind.magic, "invalid pack format");
        let size = u64::from_le_bytes(footer[..8].try_into()?);
        ensure!(
            (1..=MAX_INDEX as u64).contains(&size),
            "invalid pack index length"
        );
        let payload = len.checked_sub(size + 16).context("truncated pack")?;
        file.seek(SeekFrom::Start(payload))?;
        let mut index = vec![0; size as usize];
        file.read_exact(&mut index)?;
        ensure!(blake3::hash(&index) == digest, "corrupt pack index");
        self.entries.try_reserve(index.len() / RECORD)?;
        let mut cursor = index.as_slice();
        let mut offset = 0;
        while !cursor.is_empty() {
            ensure!(cursor.len() >= BLOCK_HEADER, "truncated pack block");
            let size = number(cursor);
            let count = number(&cursor[4..]);
            let digest = Hash::from_bytes(cursor[8..BLOCK_HEADER].try_into()?);
            cursor = &cursor[BLOCK_HEADER..];
            ensure!(
                count > 0 && count <= cursor.len() / RECORD,
                "invalid pack block count"
            );
            let (records, rest) = cursor.split_at(count * RECORD);
            cursor = rest;
            let mut raw = 0usize;
            for record in records.as_chunks::<RECORD>().0 {
                let id = Hash::from_bytes(record[..32].try_into()?);
                let start = raw;
                raw = raw
                    .checked_add(number(&record[32..]))
                    .context("pack offset overflow")?;
                ensure!(
                    raw <= BLOCK || (count == 1 && raw <= limit(kind.name)),
                    "oversize pack block"
                );
                // Multiple packs may overlap after an interrupted compaction.
                let location = Location {
                    block: self.blocks.len(),
                    start: start as u32,
                    end: raw as u32,
                };
                if let Some(old) = self.entries.insert(id, location) {
                    ensure!(
                        old.block < self.blocks.len()
                            && self.blocks[old.block].file != self.files.len(),
                        "duplicate object in pack"
                    );
                }
            }
            ensure!(
                size > 0 && size <= zstd::zstd_safe::compress_bound(raw),
                "invalid compressed block length"
            );
            let block = Block {
                file: self.files.len(),
                offset,
                size,
                raw,
                digest,
            };
            offset += size as u64;
            ensure!(offset <= payload, "truncated pack payload");
            if verify {
                let data = block.decode(&mut file)?;
                let mut start = 0;
                for record in records.as_chunks::<RECORD>().0 {
                    let end = start + number(&record[32..]);
                    ensure!(
                        blake3::hash(&data[start..end]).as_bytes() == &record[..32],
                        "corrupt packed object"
                    );
                    start = end;
                }
            }
            self.blocks.push(block);
        }
        ensure!(offset == payload, "pack has unindexed bytes");
        self.files.push(Source {
            path: path.into(),
            len,
            modified: metadata.modified()?,
        });
        Ok(())
    }

    fn get(&mut self, id: Hash, max: usize) -> Result<Option<Vec<u8>>> {
        let Some(&loc) = self.entries.get(&id) else {
            return Ok(None);
        };
        ensure!(
            (loc.end - loc.start) as usize <= max,
            "packed object exceeds size limit"
        );
        let block = &self.blocks[loc.block];
        let source = &self.files[block.file];
        source.check()?;
        let range = loc.start as usize..loc.end as usize;
        let bytes = if let Some((_, data)) = self.cache.iter().find(|(i, _)| *i == loc.block) {
            data[range].to_vec()
        } else {
            let data = block.decode(&mut File::open(&source.path)?)?;
            if block.raw > BLOCK {
                // Large objects always occupy a complete block. Avoid copying.
                data
            } else {
                let bytes = data[range].to_vec();
                self.cache.push_front((loc.block, data));
                self.cache.truncate(CACHE_BLOCKS);
                bytes
            }
        };
        ensure!(blake3::hash(&bytes) == id, "corrupt packed object {id}");
        Ok(Some(bytes))
    }
}

struct Builder {
    kind: Kind,
    file: NamedTempFile,
    index: Vec<u8>,
    pending: Vec<u8>,
    records: Vec<u8>,
    seen: HashSet<Hash>,
}

impl Builder {
    fn new(meta: &Path, kind: Kind) -> Result<Self> {
        Ok(Self {
            kind,
            file: tempfile::Builder::new()
                .prefix(".pack-")
                .tempfile_in(meta)?,
            index: vec![],
            pending: vec![],
            records: vec![],
            seen: HashSet::new(),
        })
    }

    fn push(&mut self, hash: Hash, bytes: Vec<u8>) -> Result<()> {
        ensure!(
            bytes.len() <= limit(self.kind.name),
            "object exceeds size limit"
        );
        if !self.seen.insert(hash) {
            return Ok(());
        }
        if self.pending.len() + bytes.len() > BLOCK {
            self.flush()?;
        }
        self.records.extend_from_slice(hash.as_bytes());
        self.records
            .extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        if bytes.len() > BLOCK {
            self.pending = bytes;
            self.flush()?;
            self.pending = Vec::new();
        } else {
            self.pending.extend_from_slice(&bytes);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.records.is_empty() {
            return Ok(());
        }
        ensure!(
            self.index.len() + BLOCK_HEADER + self.records.len() <= MAX_INDEX,
            "pack index exceeds size limit"
        );
        let compressed = zstd::bulk::compress(&self.pending, 3)?;
        self.file.write_all(&compressed)?;
        self.index
            .extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        self.index
            .extend_from_slice(&((self.records.len() / RECORD) as u32).to_le_bytes());
        self.index
            .extend_from_slice(blake3::hash(&compressed).as_bytes());
        self.index.append(&mut self.records);
        self.pending.clear();
        Ok(())
    }

    fn stage(mut self) -> Result<Staged> {
        self.flush()?;
        let digest = blake3::hash(&self.index);
        self.file.write_all(&self.index)?;
        self.file
            .write_all(&(self.index.len() as u64).to_le_bytes())?;
        self.file.write_all(self.kind.magic)?;
        self.file.as_file().sync_all()?;
        drop(self.index);
        drop(self.seen);
        // Verify the on-disk copy before exposing it or pruning any old data.
        Catalog::default().add(self.file.path(), self.kind, digest, true)?;
        Ok(Staged {
            kind: self.kind,
            file: self.file,
            digest,
        })
    }
}

struct Staged {
    kind: Kind,
    file: NamedTempFile,
    digest: Hash,
}

impl Staged {
    fn publish(self, store: &Store) -> Result<PathBuf> {
        directory(&store.meta)?;
        let dir = store.meta.join(self.kind.dir);
        let digest = self.digest;
        match fs::create_dir(&dir) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => directory(&dir)?,
            Err(e) => return Err(e.into()),
        }
        let path = dir.join(format!("{digest}.pack"));
        match self.file.persist_noclobber(&path) {
            Ok(_) => (),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                Catalog::default().add(&path, self.kind, digest, true)?;
            }
            Err(e) => return Err(e.error.into()),
        }
        sync(&dir)?;
        // Also persist the parent directory on retries if a previous
        // attempt created packs/ and failed before its directory sync.
        sync(&store.meta)?;
        *store.packs.catalogs[self.kind.slot].lock().unwrap() = None;
        Ok(path)
    }
}

struct OldObjects {
    loose: Vec<String>,
    packs: Vec<Source>,
}

impl Store {
    fn catalog<T>(&self, kind: Kind, f: impl FnOnce(&mut Catalog) -> Result<T>) -> Result<T> {
        let mut guard = self.packs.catalogs[kind.slot].lock().unwrap();
        if guard.is_none() {
            *guard = Some(Catalog::load(&self.meta, kind, false)?);
        }
        f(guard.as_mut().unwrap())
    }

    pub fn is_packed(&self, id: &str) -> Result<bool> {
        validate_hash(id)?;
        let hash = Hash::from_hex(id)?;
        self.catalog(BLOBS, |c| Ok(c.entries.contains_key(&hash)))
    }

    /// One metadata check per pack instead of one per referenced object.
    pub(super) fn unpacked_ids<'a>(
        &self,
        name: &str,
        ids: impl Iterator<Item = &'a String>,
    ) -> Result<BTreeSet<&'a String>> {
        self.catalog(kind(name)?, |c| {
            for source in &c.files {
                source.check()?;
            }
            let mut loose = BTreeSet::new();
            for id in ids {
                validate_hash(id)?;
                if c.entries.is_empty() || !c.entries.contains_key(&Hash::from_hex(id)?) {
                    loose.insert(id);
                }
            }
            Ok(loose)
        })
    }

    /// Keep full-store scans sequential even if the inventory was sorted
    /// by hash. Loose objects follow the last pack in their original order.
    pub fn order_objects_for_backup(&self, name: &str, ids: &mut [String]) -> Result<()> {
        self.catalog(kind(name)?, |c| {
            for id in ids.iter() {
                validate_hash(id)?;
            }
            if c.entries.is_empty() {
                return Ok(());
            }
            ids.sort_by_cached_key(|id| {
                Hash::from_hex(id)
                    .ok()
                    .and_then(|hash| c.entries.get(&hash))
                    .map_or((usize::MAX, 0, 0), |loc| (loc.block, loc.start, loc.end))
            });
            Ok(())
        })
    }

    pub(super) fn packed_object(
        &self,
        name: &str,
        id: &str,
        max: usize,
    ) -> Result<Option<Vec<u8>>> {
        validate_hash(id)?;
        self.catalog(kind(name)?, |c| c.get(Hash::from_hex(id)?, max))
    }

    pub(super) fn packed_ids(&self, name: &str) -> Result<Vec<String>> {
        self.catalog(kind(name)?, |c| {
            Ok(c.entries.keys().map(ToString::to_string).collect())
        })
    }

    /// All physical copies matter. A crash between publication and cleanup
    /// can leave the same object in multiple packs or in a loose shard too.
    pub fn verify_packs(&self) -> Result<()> {
        for kind in KINDS {
            let c = Catalog::load(&self.meta, kind, true)?;
            if !c.entries.is_empty() {
                for id in self.loose_objects(kind.name)? {
                    if c.entries.contains_key(&Hash::from_hex(&id)?) {
                        self.read_loose(kind.name, &id, limit(kind.name))?;
                    }
                }
            }
        }
        Ok(())
    }

    /// A batch can be fed from a streaming file scan. No loose file is
    /// written and no input blob is visible until the entire batch verifies.
    pub fn put_blobs(
        &self,
        blobs: impl IntoIterator<Item = Result<(String, Vec<u8>)>>,
    ) -> Result<usize> {
        let _writer = self.packs.writer.lock().unwrap();
        let loose = self.loose_objects("blobs")?;
        let mut builder = Builder::new(&self.meta, BLOBS)?;
        for item in blobs {
            let (id, bytes) = item?;
            let hash = blake3::hash(&bytes);
            ensure!(hash.to_hex().as_str() == id, "incorrect batch blob ID");
            if loose.binary_search(&id).is_ok()
                || self.catalog(BLOBS, |c| Ok(c.entries.contains_key(&hash)))?
            {
                self.blob(&id)?;
            } else {
                builder.push(hash, bytes)?;
            }
        }
        let count = builder.seen.len();
        if count != 0 {
            builder.stage()?.publish(self)?;
        }
        Ok(count)
    }

    /// Return newly packed counts in blob, revision and operation order.
    /// Stage every kind before publishing any replacements, then make them
    /// all durable before pruning old copies. No references change.
    pub fn pack_all(&self) -> Result<[usize; 3]> {
        ensure!(
            self.pending.lock().unwrap().is_none(),
            "cannot compact during a save"
        );
        let _writer = self.packs.writer.lock().unwrap();
        let mut counts = [0; 3];
        let mut staged = vec![];
        for kind in KINDS {
            if let Some((count, pack, old)) = self.stage_kind(kind)? {
                counts[kind.slot] = count;
                staged.push((pack, old));
            }
        }

        let mut published = vec![];
        for (pack, old) in staged {
            let kind = pack.kind;
            published.push((kind, pack.publish(self)?, old));
        }
        for (kind, replacement, old) in published {
            self.prune_objects(kind, &replacement, old)?;
        }
        for kind in KINDS {
            self.prune_shards(kind)?;
        }
        Ok(counts)
    }

    fn stage_kind(&self, kind: Kind) -> Result<Option<(usize, Staged, OldObjects)>> {
        let mut loose = self.loose_objects(kind.name)?;
        let mut c = Catalog::load(&self.meta, kind, true)?;
        if loose.is_empty() && c.files.len() <= 1 {
            return Ok(None);
        }
        let mut builder = Builder::new(&self.meta, kind)?;
        let max = limit(kind.name);
        // Keep locality, avoiding random decompression during repacking.
        let mut ids: Vec<_> = c.entries.keys().copied().collect();
        ids.sort_by_cached_key(|id| {
            let loc = c.entries[id];
            (loc.block, loc.start, loc.end)
        });
        for hash in ids {
            builder.push(hash, c.get(hash, max)?.unwrap())?;
        }
        let before = builder.seen.len();
        if kind.name == BLOBS.name && loose.len() > 1 {
            // Group similar snapshot chunks, keeping incompressible large
            // files from splitting them across blocks. Read one object at a
            // time. Metadata sizes are ordering hints, never read bounds.
            let mut ordered = Vec::with_capacity(loose.len());
            for id in loose {
                let info = fs::symlink_metadata(self.path(kind.name, &id, false)?)?;
                ensure!(info.is_file(), "invalid loose blob {id}");
                ordered.push((info.len(), id));
            }
            ordered.sort_unstable();
            loose = ordered.into_iter().map(|(_, id)| id).collect();
        }
        for id in &loose {
            builder.push(Hash::from_hex(id)?, self.read_loose(kind.name, id, max)?)?;
        }
        let count = builder.seen.len() - before;
        let old = OldObjects {
            loose,
            packs: c.files,
        };
        Ok(Some((count, builder.stage()?, old)))
    }

    fn prune_objects(&self, kind: Kind, path: &Path, old: OldObjects) -> Result<()> {
        let mut catalog = self.packs.catalogs[kind.slot].lock().unwrap();
        *catalog = None;
        for source in old.packs {
            if source.path != path {
                source.check()?;
                fs::remove_file(source.path)?;
            }
        }
        sync(path.parent().unwrap())?;
        for id in old.loose {
            let file = self.path(kind.name, &id, false)?;
            regular(&file)?;
            fs::remove_file(&file)?;
        }
        Ok(())
    }

    fn prune_shards(&self, kind: Kind) -> Result<()> {
        // Include empty shards left by an interrupted cleanup. Never
        // recursively delete metadata or remove a newly populated shard.
        let root = self.kind_dir(kind.name)?;
        for item in fs::read_dir(&root)? {
            let item = item?;
            let name = item.file_name();
            ensure!(
                name.to_str().is_some_and(|s| s.len() == 2 && is_hex(s))
                    && item.file_type()?.is_dir(),
                "invalid loose object shard"
            );
            let shard = item.path();
            match fs::remove_dir(&shard) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => sync(&shard)?,
                Err(e) => return Err(e.into()),
            }
        }
        sync(&root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(bytes: &[u8]) -> Result<(String, Vec<u8>)> {
        Ok((blake3::hash(bytes).to_string(), bytes.to_vec()))
    }

    fn files(store: &Store) -> Result<Vec<PathBuf>> {
        Ok(fs::read_dir(store.meta.join("packs"))?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<io::Result<_>>()?)
    }

    #[test]
    fn direct_pack_roundtrip_including_empty_large_and_duplicate_blobs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::init(dir.path())?;
        let large = vec![42; BLOCK * 2 + 17];
        let (empty, _) = item(b"")?;
        let (small, _) = item(b"small")?;
        let (big, _) = item(&large)?;
        assert_eq!(
            store.put_blobs([item(b""), item(&large), item(b"small"), item(b"")])?,
            3
        );
        assert_eq!(store.put_blobs([item(&large), item(b"small")])?, 0);
        assert_eq!(store.put_blob(b"small")?, small);
        assert!(store.loose_objects("blobs")?.is_empty());
        assert_eq!(files(&store)?.len(), 1);
        assert!(store.packed_object("blobs", &big, BLOCK).is_err());
        assert_eq!(store.blob(&empty)?, b"");
        assert_eq!(store.blob(&small)?, b"small");
        assert_eq!(store.blob(&big)?, large);
        assert!(store.is_packed(&big)?);
        assert!(store.is_packed(&big.to_uppercase()).is_err());
        let mut rev = store.revision(&store.state.branches["main"])?;
        rev.tree.insert(
            "file".into(),
            Entry {
                hash: small.clone(),
                mode: REGULAR,
            },
        );
        let id = store.put_revision(&rev)?;
        let head = store.head().to_owned();
        assert_eq!(store.pack_all()?[0], 1); // new manifest
        assert_eq!(store.pack_all()?[0], 0);
        assert_eq!(files(&store)?.len(), 1);
        assert_eq!(fs::read_dir(store.meta.join("blobs"))?.count(), 0);
        drop(store);
        let store = Store::open(dir.path())?;
        assert_eq!(store.head(), head);
        assert_eq!(store.revision(&id)?, rev);
        assert_eq!(store.blob(&big)?, large);
        assert_eq!(store.objects("blobs")?.len(), 4);
        store.verify_packs()
    }

    #[test]
    fn failed_batches_and_redundant_copies_are_safe() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::init(dir.path())?;
        let loose = store.put_blob(b"loose")?;
        let (shared, _) = item(b"shared")?;
        assert!(store
            .put_blobs([item(b"shared"), Ok((loose.clone(), vec![]))])
            .is_err());
        assert!(store
            .put_blobs([item(b"shared"), Err(anyhow::anyhow!("scan failed"))])
            .is_err());
        assert_eq!(store.objects("blobs")?, vec![loose.clone()]);
        assert_eq!(store.put_blobs([item(b"shared"), item(b"loose")])?, 1);
        assert_eq!(store.put_blobs([item(b"more")])?, 1);
        assert_eq!(files(&store)?.len(), 2);
        // Emulate a stopped cleanup, with a loose copy left in place.
        let duplicate = store.path("blobs", &shared, true)?;
        fs::write(&duplicate, b"corrupt")?;
        assert!(store.verify_packs().is_err());
        assert!(store.pack_all().is_err());
        assert_eq!(store.blob(&loose)?, b"loose");
        fs::write(&duplicate, zstd::bulk::compress(b"shared", 3)?)?;
        store.verify_packs()?;
        assert_eq!(store.pack_all()?[0], 1);
        assert_eq!(files(&store)?.len(), 1);
        assert_eq!(store.objects("blobs")?.len(), 3);
        assert!(!duplicate.exists());
        assert_eq!(store.blob(&shared)?, b"shared");
        store.verify_packs()
    }

    #[test]
    fn backup_order_matches_block_and_loose_reads() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::init(dir.path())?;
        let loose = store.put_blob(b"loose")?;
        let blobs = [
            item(b"first")?,
            item(&vec![3; BLOCK + 1])?,
            item(b"third")?,
            item(b"fourth")?,
        ];
        store.put_blobs(blobs.iter().cloned().map(Ok))?;
        let mut ids = store.objects("blobs")?;
        assert_eq!(
            store.unpacked_ids("blobs", ids.iter())?,
            BTreeSet::from([&loose])
        );
        store.order_objects_for_backup("blobs", &mut ids)?;
        assert_eq!(ids.pop(), Some(loose));
        assert_eq!(ids, blobs.map(|(id, _)| id));
        Ok(())
    }

    #[test]
    fn history_and_workspace_operations_leave_blob_catalog_unloaded() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::init(dir.path())?;
        let blob = store.put_blob(b"sample")?;
        let revision = store.state.branches["main"].clone();
        let op = store.head().to_owned();
        assert_eq!(store.pack_all()?, [1, 1, 1]);
        drop(store);

        let mut store = Store::open(dir.path())?;
        assert!(store.packs.catalogs[BLOBS.slot].lock().unwrap().is_none());
        assert_eq!(store.operation(&op)?.state, store.state);
        assert!(store.summary(&revision)?.parents.is_empty());
        store.persist("New operation")?;
        assert!(store.packs.catalogs[BLOBS.slot].lock().unwrap().is_none());
        assert_eq!(store.pack_all()?, [0, 0, 1]);
        assert_eq!(store.operation(store.head())?.previous, Some(op.clone()));
        assert!(store.operation(&revision).is_err());
        assert!(store.summary(&op).is_err());
        assert!(store.blob(&op).is_err());
        assert_eq!(store.blob(&blob)?, b"sample");
        assert!(store.packed_ids("../blobs").is_err());
        assert!(store
            .unpacked_ids("operations", [&op.to_uppercase()].into_iter())
            .is_err());
        store.verify_packs()
    }

    #[test]
    fn invalid_history_aborts_before_publishing_or_pruning_any_kind() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::init(dir.path())?;
        let id = store.put_blob(b"unpacked")?;
        let operation = store.path("operations", store.head(), false)?;
        let saved = fs::read(&operation)?;
        fs::write(&operation, b"invalid")?;
        assert!(store.pack_all().is_err());
        for kind in KINDS {
            assert!(!store.meta.join(kind.dir).exists());
            assert_eq!(store.loose_objects(kind.name)?.len(), 1);
        }
        fs::write(&operation, saved)?;
        assert_eq!(store.pack_all()?, [1, 1, 1]);

        let blob_pack = files(&store)?.pop().unwrap();
        let misplaced = store
            .meta
            .join("revisions-packs")
            .join(blob_pack.file_name().unwrap());
        fs::copy(&blob_pack, &misplaced)?;
        let next = store.put_blob(b"new")?;
        assert!(store.verify_packs().is_err());
        assert!(store.pack_all().is_err());
        assert_eq!(store.loose_objects("blobs")?, vec![next]);
        assert_eq!(store.blob(&id)?, b"unpacked");
        fs::remove_file(misplaced)?;
        assert_eq!(store.pack_all()?, [1, 0, 0]);
        store.verify_packs()
    }

    #[test]
    fn rejects_corrupt_payload_index_footer_and_truncation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::init(dir.path())?;
        let hash = store.put_blob(b"hello")?;
        store.pack_all()?;
        let path = files(&store)?.pop().unwrap();
        let original = fs::read(&path)?;
        drop(store);
        for offset in [
            0,
            original.len() - 17,
            original.len() - 16,
            original.len() - 1,
            original.len(),
        ] {
            let mut bytes = original.clone();
            if offset == original.len() {
                bytes.truncate(10);
            } else {
                bytes[offset] ^= 1;
            }
            fs::write(&path, &bytes)?;
            let store = Store::open(dir.path())?;
            assert!(store.verify_packs().is_err());
            assert!(store.blob(&hash).is_err());
            assert!(store.pack_all().is_err());
            assert_eq!(fs::read(&path)?, bytes);
        }
        Ok(())
    }

    #[test]
    fn rejects_malformed_index_even_with_matching_filename() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::init(dir.path())?;
        store.put_blobs([item(b"a"), item(b"b")])?;
        let path = files(&store)?.pop().unwrap();
        let original = fs::read(&path)?;
        fs::remove_file(&path)?;
        let end = original.len() - 16;
        let start = end - BLOCK_HEADER - 2 * RECORD;
        for offset in [0, 4, BLOCK_HEADER + RECORD + 32] {
            let mut bytes = original.clone();
            let index = &mut bytes[start..end];
            index[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            let name = format!("{}.pack", blake3::hash(index));
            let altered = path.with_file_name(name);
            fs::write(&altered, bytes)?;
            assert!(Catalog::load(&store.meta, BLOBS, false).is_err());
            fs::remove_file(altered)?;
        }
        Ok(())
    }

    #[test]
    fn random_access_is_block_local_and_verification_covers_cold_blocks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::init(dir.path())?;
        store.put_blobs((0..40).map(|i| item(&vec![i; BLOCK])))?;
        for i in (0..40).rev() {
            let (hash, data) = item(&vec![i; BLOCK])?;
            assert_eq!(store.blob(&hash)?, data);
        }
        store.catalog(BLOBS, |c| {
            assert!(c.cache.len() <= CACHE_BLOCKS);
            Ok(())
        })?;
        let path = files(&store)?.pop().unwrap();
        drop(store);
        File::options().write(true).open(path)?.write_all(&[0])?;
        let store = Store::open(dir.path())?;
        let (hash, data) = item(&vec![39; BLOCK])?;
        assert_eq!(store.blob(&hash)?, data);
        assert!(store.verify_packs().is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_to_pack_files_and_directories() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let store = Store::init(dir.path())?;
        let id = store.put_blob(b"test")?;
        store.pack_all()?;
        assert_eq!(store.blob(&id)?, b"test");
        let path = files(&store)?.pop().unwrap();
        let hidden = dir.path().join("outside");
        fs::rename(&path, &hidden)?;
        symlink(&hidden, &path)?;
        assert!(store.blob(&id).is_err());
        assert!(store.verify_packs().is_err());
        fs::remove_file(&path)?;
        fs::rename(&hidden, &path)?;
        let packs = store.meta.join("packs");
        fs::rename(&packs, &hidden)?;
        symlink(&hidden, &packs)?;
        assert!(store.blob(&id).is_err());
        assert!(store.put_blobs([item(b"new")]).is_err());
        assert!(store.verify_packs().is_err());
        Ok(())
    }
}
