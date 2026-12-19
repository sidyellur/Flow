//! Conservative, line-oriented three-way merging for concurrent edits.

use crate::{Conflict, Patch};
use std::collections::BTreeSet;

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
    paths
        .into_iter()
        .map(|path| Conflict {
            path: path.into(),
            kind: "file_directory".into(),
            base: None,
            ours: ours.get(path).cloned().flatten(),
            theirs: theirs.get(path).cloned().flatten(),
        })
        .collect()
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
    use proptest::prelude::*;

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
