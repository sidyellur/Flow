//! Shared three-way integration. Callers supply immutable storage and publish
//! the resulting patch only after checking the complete tree and their policy.

mod history;
pub use history::{walk, Relation};

use crate::{Conflict, FileEntry, Patch, SYMLINK};
use std::{collections::BTreeSet, future::Future};

// Diff cost grows with lines and edit distance. Keep it bounded for server
// workers. A single writer can still add, edit or delete any file size.
const MAX_TEXT_BYTES: usize = 256 * 1024;
const MAX_LINES: usize = 4096;

/// Catch a file added at the same location as a directory on the other side.
/// A removal of an existing file paired with an opposing edit at that exact
/// path is a delete/edit conflict, already covered by `merge_bytes`.
pub fn path_collisions(ours: &Patch, theirs: &Patch) -> Vec<Conflict> {
    let mut paths = BTreeSet::new();
    for (side, other) in [(ours, theirs), (theirs, ours)] {
        for (path, hash) in side {
            if hash.is_none() || other.contains_key(path) {
                continue;
            }
            for (index, _) in path.match_indices('/') {
                let parent = &path[..index];
                if matches!(other.get(parent), Some(Some(_))) && !side.contains_key(parent) {
                    paths.insert(parent);
                    paths.insert(path.as_str());
                }
            }
        }
    }
    let hash = |side: &Patch, path: &str| {
        side.get(path)?.as_deref().map(|value| {
            // Patches contain validated entries. Conflict readers fetch the
            // raw blob, even when the entry carries a mode tag.
            value.split_once(':').map_or(value, |(_, id)| id).to_owned()
        })
    };
    paths
        .into_iter()
        .map(|path| Conflict {
            path: path.into(),
            kind: "file_directory".into(),
            base: None,
            ours: hash(ours, path),
            theirs: hash(theirs, path),
        })
        .collect()
}

/// Storage bound to one repository and merge base. Only overlapping changes
/// need a base lookup, and only concurrent content edits need any blob I/O.
pub trait Storage {
    type Error;
    fn base(
        &mut self,
        path: &str,
    ) -> impl Future<Output = Result<Option<FileEntry>, Self::Error>> + Send;
    fn blob(&mut self, hash: &str) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send;
    fn put(&mut self, data: Vec<u8>) -> impl Future<Output = Result<String, Self::Error>> + Send;
    fn invalid(message: String) -> Self::Error;
}

#[derive(Debug)]
pub enum Outcome {
    Merged(Patch),
    Conflicts(Vec<Conflict>),
}

/// The destination is always the first parent. On submit the user's
/// workspace is the second parent, so present its conflicts as "ours".
pub fn swap_sides(conflicts: &mut [Conflict]) {
    for conflict in conflicts {
        std::mem::swap(&mut conflict.ours, &mut conflict.theirs);
    }
}

/// Replay validated edits relative to the same base. The returned patch is
/// relative to the destination. Its input diff can be restricted to paths
/// intersecting the incoming changes (including ancestors and descendants).
pub async fn reconcile<S: Storage>(
    store: &mut S,
    current: Patch,
    mut incoming: Patch,
) -> Result<Outcome, S::Error> {
    let mut conflicts = path_collisions(&current, &incoming);
    for (path, left) in current {
        let Some(right) = incoming.get(&path) else {
            continue;
        };
        if &left == right {
            incoming.remove(&path);
            continue;
        }
        let decode = |s: &Option<String>| {
            s.as_deref()
                .map(FileEntry::decode)
                .transpose()
                .map_err(S::invalid)
        };
        let base = store.base(&path).await?;
        let ours = decode(&left)?;
        let theirs = decode(right)?;
        let conflict = |kind: &str| Conflict {
            path: path.clone(),
            kind: kind.into(),
            base: base.as_ref().map(|e| e.hash.clone()),
            ours: ours.as_ref().map(|e| e.hash.clone()),
            theirs: theirs.as_ref().map(|e| e.hash.clone()),
        };
        let (Some(b), Some(o), Some(t)) = (&base, &ours, &theirs) else {
            conflicts.push(conflict(if base.is_none() {
                "add_add"
            } else {
                "delete_edit"
            }));
            continue;
        };
        // A link target is an indivisible value. Never line-merge links or
        // turn an ordinary content edit into a link by combining modes.
        if [b, o, t].iter().any(|e| e.mode == SYMLINK) {
            conflicts.push(conflict("symlink_or_type"));
            continue;
        }
        // With two regular-file modes, concurrent permission changes always
        // agree. Resolve permissions independently of contents, even for binary files.
        let mode = if o.mode == b.mode { t.mode } else { o.mode };
        let hash = if o.hash == b.hash {
            t.hash.clone()
        } else if t.hash == b.hash || o.hash == t.hash {
            o.hash.clone()
        } else {
            match merge_bytes(
                Some(&store.blob(&b.hash).await?),
                Some(&store.blob(&o.hash).await?),
                Some(&store.blob(&t.hash).await?),
            ) {
                Ok(Some(bytes)) => store.put(bytes).await?,
                Ok(None) => return Err(S::invalid("Unexpected deletion in a text merge".into())),
                Err(kind) => {
                    conflicts.push(conflict(kind));
                    continue;
                }
            }
        };
        let entry = FileEntry { hash, mode };
        if &entry == o {
            incoming.remove(&path);
        } else {
            incoming.insert(path, Some(entry.encode()));
        }
    }
    Ok(if conflicts.is_empty() {
        Outcome::Merged(incoming)
    } else {
        Outcome::Conflicts(conflicts)
    })
}

fn text(data: &[u8]) -> Result<&str, &'static str> {
    if data.len() > MAX_TEXT_BYTES {
        return Err("too_large");
    }
    if data.contains(&0) {
        return Err("binary");
    }
    let input = std::str::from_utf8(data).map_err(|_| "binary")?;
    if input.lines().count() > MAX_LINES {
        return Err("too_large");
    }
    Ok(input)
}

/// Merge one repository path. None denotes an absent file, including
/// deletions. Conflicts return stable kinds rather than conflict-marker bytes.
pub fn merge_bytes(
    base: Option<&[u8]>,
    ours: Option<&[u8]>,
    theirs: Option<&[u8]>,
) -> Result<Option<Vec<u8>>, &'static str> {
    if ours == theirs || theirs == base {
        return Ok(ours.map(<[u8]>::to_vec));
    }
    if ours == base {
        return Ok(theirs.map(<[u8]>::to_vec));
    }
    match (base, ours, theirs) {
        (None, _, _) => Err("add_add"),
        (_, None, _) | (_, _, None) => Err("delete_edit"),
        (Some(base), Some(ours), Some(theirs)) => {
            diffy::merge(text(base)?, text(ours)?, text(theirs)?)
                .map(|merged| Some(merged.into_bytes()))
                .map_err(|_| "overlap")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EXECUTABLE, REGULAR};
    use futures_executor::block_on;
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Memory {
        bases: BTreeMap<String, Option<FileEntry>>,
        blobs: BTreeMap<String, Vec<u8>>,
    }

    impl Storage for Memory {
        type Error = String;
        async fn base(&mut self, path: &str) -> Result<Option<FileEntry>, String> {
            self.bases
                .get(path)
                .cloned()
                .ok_or("unexpected lookup".into())
        }
        async fn blob(&mut self, hash: &str) -> Result<Vec<u8>, String> {
            self.blobs
                .get(hash)
                .cloned()
                .ok_or("unexpected read".into())
        }
        async fn put(&mut self, bytes: Vec<u8>) -> Result<String, String> {
            self.blobs.insert("d".repeat(64), bytes);
            Ok("d".repeat(64))
        }
        fn invalid(message: String) -> String {
            message
        }
    }

    fn file(id: &str, mode: u32) -> FileEntry {
        FileEntry {
            hash: id.repeat(64),
            mode,
        }
    }

    fn edit(id: &str, mode: u32) -> Patch {
        Patch::from([("run".into(), Some(file(id, mode).encode()))])
    }

    #[test]
    fn disjoint_and_identical_changes_need_no_storage_access() {
        let mut store = Memory::default();
        let mut current = edit("a", SYMLINK);
        current.insert("gone".into(), None);
        let mut incoming = current.clone();
        current.insert("left".into(), Some(file("a", REGULAR).encode()));
        incoming.insert("right".into(), Some(file("b", EXECUTABLE).encode()));
        let Outcome::Merged(patch) = block_on(reconcile(&mut store, current, incoming)).unwrap()
        else {
            panic!("disjoint changes conflicted")
        };
        assert_eq!(
            patch,
            Patch::from([("right".into(), Some(file("b", EXECUTABLE).encode()))])
        );
        assert!(store.blobs.is_empty());
    }

    #[test]
    fn mode_and_content_edits_combine_without_reading_blobs() {
        let mut store = Memory::default();
        for (before, after) in [(REGULAR, EXECUTABLE), (EXECUTABLE, REGULAR)] {
            store.bases.insert("run".into(), Some(file("a", before)));
            for (current, incoming) in [
                (edit("a", after), edit("b", before)),
                (edit("b", before), edit("a", after)),
            ] {
                let Outcome::Merged(patch) =
                    block_on(reconcile(&mut store, current, incoming)).unwrap()
                else {
                    panic!("mode change conflicted with content change")
                };
                assert_eq!(patch, edit("b", after));
            }
        }
        assert!(store.blobs.is_empty());
    }

    #[test]
    fn line_merge_reads_raw_blobs_and_preserves_the_new_mode() {
        let mut store = Memory::default();
        store.bases.insert("run".into(), Some(file("a", REGULAR)));
        store.blobs.insert("a".repeat(64), b"a\nb\nc".to_vec());
        store.blobs.insert("b".repeat(64), b"A\nb\nc".to_vec());
        store.blobs.insert("c".repeat(64), b"a\nb\nC".to_vec());
        let outcome = block_on(reconcile(
            &mut store,
            edit("b", EXECUTABLE),
            edit("c", REGULAR),
        ))
        .unwrap();
        let Outcome::Merged(patch) = outcome else {
            panic!("unexpected conflict")
        };
        assert_eq!(patch, edit("d", EXECUTABLE));
        assert_eq!(store.blobs[&"d".repeat(64)], b"A\nb\nC");
    }

    #[test]
    fn concurrent_type_and_shape_changes_expose_only_raw_hashes() {
        let mut store = Memory::default();
        store.bases.insert("run".into(), Some(file("a", REGULAR)));
        store.bases.insert("added".into(), None);
        let mut current = edit("b", SYMLINK);
        let mut incoming = edit("c", EXECUTABLE);
        current.insert("dir".into(), Some(file("b", SYMLINK).encode()));
        incoming.insert("dir/script".into(), Some(file("c", EXECUTABLE).encode()));
        current.insert("added".into(), Some(file("c", EXECUTABLE).encode()));
        incoming.insert("added".into(), Some(file("c", REGULAR).encode()));
        let Outcome::Conflicts(mut conflicts) =
            block_on(reconcile(&mut store, current, incoming)).unwrap()
        else {
            panic!("incompatible types merged")
        };
        assert_eq!(conflicts.len(), 4);
        assert_eq!(conflicts[0].ours, Some("b".repeat(64)));
        assert_eq!(conflicts[1].theirs, Some("c".repeat(64)));
        assert_eq!(conflicts[2].kind, "add_add");
        assert_eq!(conflicts[3].kind, "symlink_or_type");
        swap_sides(&mut conflicts);
        assert_eq!(conflicts[3].base, Some("a".repeat(64)));
        assert_eq!(conflicts[3].ours, Some("c".repeat(64)));
        assert_eq!(conflicts[3].theirs, Some("b".repeat(64)));
        assert!(store.blobs.is_empty());
    }

    #[test]
    fn conflicting_file_and_directory_creations_are_grouped_by_path() {
        let ours = Patch::from([
            ("dir/file".into(), Some("1".into())),
            ("dir/sub/other".into(), Some("2".into())),
            ("dir-b".into(), Some("3".into())),
        ]);
        let theirs = Patch::from([("dir".into(), Some("4".into()))]);
        let conflicts = path_collisions(&ours, &theirs);
        let paths: Vec<_> = conflicts.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, ["dir", "dir/file", "dir/sub/other"]);
        assert_eq!(conflicts[0].theirs.as_deref(), Some("4"));
        assert_eq!(conflicts[1].ours.as_deref(), Some("1"));
        assert_eq!(
            path_collisions(&theirs, &ours)[0].ours.as_deref(),
            Some("4")
        );
        let removal = Patch::from([("dir".into(), None)]);
        assert!(path_collisions(&ours, &removal).is_empty());
    }

    #[test]
    fn combines_disjoint_line_edits_without_touching_newlines() {
        let original = b"alpha\r\nunchanged\r\nbeta";
        let a = b"Alpha\r\nunchanged\r\nbeta";
        let b = b"alpha\r\nunchanged\r\nBeta";
        assert_eq!(
            merge_bytes(Some(original), Some(a), Some(b)),
            Ok(Some(b"Alpha\r\nunchanged\r\nBeta".to_vec()))
        );
    }

    #[test]
    fn incompatible_edits_cannot_publish_conflict_markers() {
        let ours: Option<&[u8]> = Some(b"ours\n");
        let theirs: Option<&[u8]> = Some(b"theirs\n");
        let base: Option<&[u8]> = Some(b"base\n");
        assert_eq!(merge_bytes(base, ours, theirs), Err("overlap"));
        assert_eq!(merge_bytes(None, ours, theirs), Err("add_add"));
        assert_eq!(merge_bytes(base, None, theirs), Err("delete_edit"));
        assert_eq!(merge_bytes(base, ours, None), Err("delete_edit"));
        assert_eq!(merge_bytes(Some(b"\0"), ours, theirs), Err("binary"));
        assert_eq!(merge_bytes(base, Some(&[255]), theirs), Err("binary"));
        assert_eq!(
            merge_bytes(base, ours, Some(&vec![b'a'; MAX_TEXT_BYTES + 1])),
            Err("too_large")
        );
        assert_eq!(
            merge_bytes(base, ours, Some(&vec![b'\n'; MAX_LINES + 1])),
            Err("too_large")
        );
    }

    proptest! {
        #[test]
        fn isolated_line_edits_keep_both_changes(first in 0..24usize, gap in 2..8usize) {
            let base: Vec<String> = (0..32).map(|i| format!("line {i}\n")).collect();
            let mut left = base.clone();
            let mut right = base.clone();
            left[first] = "edited on left\n".into();
            right[first + gap] = "edited on right\n".into();
            let mut expected = left.clone();
            expected[first + gap] = right[first + gap].clone();
            for (ours, theirs) in [(&left, &right), (&right, &left)] {
                let result = merge_bytes(
                    Some(base.concat().as_bytes()),
                    Some(ours.concat().as_bytes()),
                    Some(theirs.concat().as_bytes()),
                );
                prop_assert_eq!(result, Ok(Some(expected.concat().into_bytes())));
            }
        }

        #[test]
        fn agrees_on_identity_and_single_writer(base: Option<Vec<u8>>, edit: Option<Vec<u8>>) {
            let original = base.as_deref();
            let updated = edit.as_deref();
            prop_assert_eq!(merge_bytes(original, updated, original), Ok(edit.clone()));
            prop_assert_eq!(merge_bytes(original, original, updated), Ok(edit.clone()));
            prop_assert_eq!(merge_bytes(original, updated, updated), Ok(edit));
        }
    }
}
