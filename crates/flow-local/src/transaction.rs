//! Scope a save's loose objects to a private batch. A normal edit writes
//! a blob, a snapshot chunk, an index, a revision, an operation and HEAD.
//! Their file data can reach disk together. Their names cannot: publish
//! dependencies before dependents, and make HEAD visible last.

use super::*;
use std::thread;

// Keep a fixed bound even when a scan produces thousands of loose objects.
// Large direct packs have their own durable publication protocol.
const BATCH_SIZE: usize = 32;
const WORKERS: usize = 8;

#[derive(Default)]
pub(super) struct Batch {
    files: Vec<Staged>,
    failed: bool,
}

struct Staged {
    path: PathBuf,
    phase: Phase,
    // An object found on a retry may have been linked immediately before
    // interruption. Sync its directory too, even if no new inode is needed.
    file: Option<NamedTempFile>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Blob,
    Revision,
    Operation,
}

fn sync_files(files: &[&File]) -> Result<()> {
    if files.len() <= 1 {
        for file in files {
            file.sync_all()?;
        }
        return Ok(());
    }
    let cursor = AtomicUsize::new(0);
    let run = || -> io::Result<()> {
        while let Some(file) = files.get(cursor.fetch_add(1, Ordering::Relaxed)) {
            file.sync_all()?;
        }
        Ok(())
    };
    thread::scope(|scope| -> Result<()> {
        let mut workers = Vec::new();
        for _ in 1..files.len().min(WORKERS) {
            // If thread creation is unavailable, finish remaining work here.
            let Ok(job) = thread::Builder::new().spawn_scoped(scope, run) else {
                break;
            };
            workers.push(job);
        }
        run()?;
        for job in workers {
            job.join()
                .map_err(|_| anyhow::anyhow!("storage sync worker failed"))??;
        }
        Ok(())
    })
}

impl Batch {
    pub(super) fn contains(&self, path: &Path) -> bool {
        self.files
            .iter()
            .any(|item| item.path == path && item.file.is_some())
    }

    pub(super) fn staged_reader(&self, path: &Path) -> Result<Option<File>> {
        let temp = self
            .files
            .iter()
            .find(|item| item.path == path)
            .and_then(|item| item.file.as_ref());
        temp.map(|tmp| {
            regular(tmp.path())?;
            Ok(File::open(tmp.path())?)
        })
        .transpose()
    }

    pub(super) fn push(
        &mut self,
        kind: &str,
        path: PathBuf,
        file: Option<NamedTempFile>,
    ) -> Result<()> {
        ensure!(!self.failed, "a previous storage flush failed");
        if self.files.iter().any(|item| item.path == path) {
            return Ok(());
        }
        let phase = match kind {
            "blobs" => Phase::Blob,
            "revisions" => Phase::Revision,
            "operations" => Phase::Operation,
            _ => anyhow::bail!("unknown object kind"),
        };
        // If a caller creates several revisions in one save, every parent
        // must be durable before its child can be exposed.
        if self.files.len() >= BATCH_SIZE
            || (phase == Phase::Revision
                && self.files.iter().any(|item| item.phase == Phase::Revision))
        {
            self.flush(None)?;
        }
        self.files.push(Staged { path, phase, file });
        Ok(())
    }

    pub(super) fn flush(&mut self, head: Option<&File>) -> Result<()> {
        // A fallible caller may catch an earlier drain error. Never publish
        // HEAD after an incomplete durability barrier in this transaction.
        ensure!(!self.failed, "a previous storage flush failed");
        self.failed = true;
        let roots: BTreeSet<_> = self
            .files
            .iter()
            .map(|item| item.path.parent().unwrap().parent().unwrap())
            .collect();
        let dirs: Vec<_> = roots
            .into_iter()
            .map(|root| -> Result<_> {
                directory(root.parent().unwrap())?;
                directory(root)?;
                Ok(File::open(root)?)
            })
            .collect::<Result<_>>()?;
        let files: Vec<_> = self
            .files
            .iter()
            .filter_map(|item| item.file.as_ref().map(NamedTempFile::as_file))
            .chain(head)
            .chain(dirs.iter())
            .collect();
        sync_files(&files)?;

        // All temporaries and all newly created shard names are now durable.
        // No revision may reference unstored blobs, and no operation may
        // reference an unstored revision, even after a power loss.
        self.files.sort_unstable_by_key(|item| item.phase);
        let mut files = self.files.drain(..).peekable();
        while let Some(phase) = files.peek().map(|item| item.phase) {
            let mut shards = BTreeSet::new();
            while let Some(item) = files.next_if(|item| item.phase == phase) {
                let shard = item.path.parent().unwrap();
                directory(shard)?;
                if let Some(temp) = item.file {
                    regular(temp.path())?;
                    // Confirm the name still denotes the inode we synced.
                    temp.reopen()?;
                    temp.persist_noclobber(&item.path).map_err(|e| e.error)?;
                } else {
                    regular(&item.path)?;
                }
                shards.insert(shard.to_owned());
            }
            let dirs = shards
                .into_iter()
                .map(File::open)
                .collect::<io::Result<Vec<_>>>()?;
            sync_files(&dirs.iter().collect::<Vec<_>>())?;
        }
        self.failed = false;
        Ok(())
    }
}

struct Transaction<'a> {
    store: &'a mut Store,
    prior: Option<State>,
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        self.store.pending.get_mut().unwrap().take();
        if let Some(state) = self.prior.take() {
            // An intermediate revision may have been read through the
            // private batch. Its cached chunks no longer necessarily exist.
            self.store.verified_chunks.get_mut().unwrap().clear();
            self.store.state = state;
        }
    }
}

impl Store {
    /// Stage the save and publish one operation on success. The closure may
    /// write objects and update state. Do not call persist within the closure.
    /// An aborted save can leave fully written unreachable objects, as can a
    /// process interruption. Neither can expose a partial object through HEAD.
    pub fn save_transaction<T>(
        &mut self,
        message: &str,
        save: impl FnOnce(&mut Store) -> Result<T>,
    ) -> Result<T> {
        let pending = self.pending.get_mut().unwrap();
        ensure!(pending.is_none(), "another save is in progress");
        *pending = Some(Batch::default());
        let mut transaction = Transaction {
            prior: Some(self.state.clone()),
            store: self,
        };
        let result = save(transaction.store)?;
        transaction.store.publish(message)?;
        transaction.prior = None;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(store: &mut Store, mut rev: Revision, bytes: &[u8]) -> Result<String> {
        rev.parents = vec![store.state.workspaces["default"].head.clone()];
        rev.message = "edit".into();
        rev.tree.insert(
            "first".into(),
            Entry {
                hash: store.put_blob(bytes)?,
                mode: REGULAR,
            },
        );
        let id = store.put_revision(&rev)?;
        store.state.workspaces.get_mut("default").unwrap().head = id.clone();
        Ok(id)
    }

    #[test]
    fn successful_save_publishes_complete_operation_and_parents() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::init(dir.path())?;
        let initial = store.head().to_owned();
        let id = store.save_transaction("edit", |s| {
            let old = s.revision(&s.state.branches["main"])?;
            let first = update(s, old, b"one")?;
            assert!(s.loose_objects("blobs")?.is_empty());
            let rev = s.revision(&first)?;
            assert_eq!(s.blob(&rev.tree["first"].hash)?, b"one");
            update(s, rev, b"two")
        })?;
        drop(store);
        let store = Store::open(dir.path())?;
        let op = store.operation(store.head())?;
        assert_eq!(op.previous, Some(initial));
        assert_eq!(op.state.workspaces["default"].head, id);
        let rev = store.revision(&id)?;
        let parent = store.revision(&rev.parents[0])?;
        assert_eq!(store.blob(&rev.tree["first"].hash)?, b"two");
        assert_eq!(store.blob(&parent.tree["first"].hash)?, b"one");
        Ok(())
    }

    #[test]
    fn abort_restores_state_and_discards_stages() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::init(dir.path())?;
        let before = store.state.clone();
        let initial = store.head().to_owned();
        let old = store.revision(&before.branches["main"])?;
        let result: Result<()> = store.save_transaction("abort", |s| {
            let id = update(s, old.clone(), b"failed edit")?;
            assert_eq!(s.revision(&id)?.tree.len(), 1);
            assert!(s.persist("nested").is_err());
            assert!(s.save_transaction("nested", |_| Ok(())).is_err());
            assert!(s.pack_all().is_err());
            anyhow::bail!("abort")
        });
        assert!(result.is_err());
        assert_eq!(store.state, before);
        assert!(store.objects("blobs")?.is_empty());
        assert_eq!(store.objects("revisions")?.len(), 1);
        assert_eq!(store.objects("operations")?, std::slice::from_ref(&initial));
        assert_eq!(read_head(&store.meta)?, initial);
        let saved = store.save_transaction("retry", |s| update(s, old, b"failed edit"))?;
        assert_eq!(store.revision(&saved)?.tree.len(), 1);
        Ok(())
    }

    #[test]
    fn early_drain_is_bounded_and_never_changes_head() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::init(dir.path())?;
        let initial = store.head().to_owned();
        let result: Result<()> = store.save_transaction("abort", |s| {
            for i in 0..BATCH_SIZE + 1 {
                let id = s.put_blob(&i.to_le_bytes())?;
                assert_eq!(s.put_blob(&i.to_le_bytes())?, id);
                assert_eq!(s.blob(&id)?, i.to_le_bytes());
            }
            assert_eq!(s.loose_objects("blobs")?.len(), BATCH_SIZE);
            anyhow::bail!("stop")
        });
        assert!(result.is_err());
        drop(store);
        let store = Store::open(dir.path())?;
        assert_eq!(store.head(), initial);
        for id in store.objects("blobs")? {
            store.blob(&id)?;
        }
        Ok(())
    }

    #[test]
    fn missing_stage_during_flush_never_publishes_references() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::init(dir.path())?;
        let initial = store.head().to_owned();
        let old = store.revision(&store.state.branches["main"])?;
        assert!(store
            .save_transaction("broken", |s| {
                update(s, old.clone(), b"missing")?;
                let pending = s.pending.lock().unwrap();
                let first = &pending.as_ref().unwrap().files[0];
                fs::remove_file(first.file.as_ref().unwrap().path())?;
                Ok(())
            })
            .is_err());
        assert_eq!(read_head(&store.meta)?, initial);
        assert_eq!(store.objects("revisions")?.len(), 1);
        assert_eq!(store.objects("operations")?, [initial]);
        store.save_transaction("retry", |s| update(s, old, b"missing"))?;
        Ok(())
    }

    #[test]
    fn caught_drain_error_cannot_be_turned_into_a_successful_commit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::init(dir.path())?;
        let initial = store.head().to_owned();
        let result = store.save_transaction("interrupted", |s| {
            for i in 0..BATCH_SIZE {
                s.put_blob(&i.to_le_bytes())?;
            }
            {
                let pending = s.pending.lock().unwrap();
                let first = &pending.as_ref().unwrap().files[0];
                fs::remove_file(first.file.as_ref().unwrap().path())?;
            }
            assert!(s.put_blob(b"force drain").is_err());
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(read_head(&store.meta)?, initial);
        assert_eq!(store.objects("operations")?, [initial]);
        Ok(())
    }
}
