//! A regular file retains its original bare content ID on the wire. Only
//! non-default modes carry a tag. Old clients fail closed on an unknown ID.
use crate::{validate_path, MAX_PATH_BYTES};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

pub const REGULAR: u32 = 0o100644;
pub const EXECUTABLE: u32 = 0o100755;
pub const SYMLINK: u32 = 0o120000;

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    pub hash: String,
    pub mode: u32,
}

impl FileEntry {
    pub fn decode(value: &str) -> Result<Self, String> {
        let (mode, hash) = match value.split_once(':') {
            None => (REGULAR, value),
            Some(("100755", id)) => (EXECUTABLE, id),
            Some(("120000", id)) => (SYMLINK, id),
            Some(_) => return Err("unsupported file mode".into()),
        };
        if hash.len() != 64
            || !hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("invalid file content ID".into());
        }
        Ok(Self {
            hash: hash.to_owned(),
            mode,
        })
    }

    pub fn encode(&self) -> String {
        match self.mode {
            REGULAR => self.hash.clone(),
            mode => format!("{mode:o}:{}", self.hash),
        }
    }
}

pub fn validate_link(path: &str, bytes: &[u8]) -> Result<(), String> {
    validate_path(path)?;
    if path == ".flowignore" {
        return Err(".flowignore must be a regular file".into());
    }
    let target = std::str::from_utf8(bytes).map_err(|_| "non-UTF-8 link target")?;
    if target.is_empty() || target.starts_with('/') || target.len() > MAX_PATH_BYTES {
        return Err(format!(
            "unsafe symlink at {path}. Use a relative target inside the project."
        ));
    }
    let mut depth = path.matches('/').count();
    for part in target.split('/') {
        match part {
            "" | "." => (),
            ".." => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| format!("symlink {path} escapes the checkout"))?
            }
            _ => {
                validate_path(part)?;
                depth += 1;
            }
        }
    }
    Ok(())
}

/// Validate the resulting graph, including combinations of links introduced
/// independently. A client can additionally reject traversals into local links
/// that do not appear in the new snapshot.
pub fn check_link_graph(
    links: &BTreeMap<String, String>,
    replaces: impl Fn(&str) -> bool,
    local_link: impl Fn(&str) -> bool,
) -> Result<(), String> {
    for (path, target) in links {
        validate_link(path, target.as_bytes())?;
        let mut stack: Vec<_> = path.split('/').collect();
        stack.pop();
        let mut steps: VecDeque<_> = target.split('/').collect();
        let mut expansions = 0;
        let mut virtual_dir = path
            .match_indices('/')
            .enumerate()
            .find_map(|(i, (n, _))| replaces(&path[..n]).then_some(i + 1));
        while let Some(part) = steps.pop_front() {
            match part {
                "" | "." => (),
                ".." => {
                    stack
                        .pop()
                        .ok_or_else(|| format!("symlink {path} escapes the checkout"))?;
                    if virtual_dir.is_some_and(|d| stack.len() < d) {
                        virtual_dir = None;
                    }
                }
                name => {
                    stack.push(name);
                    let prefix = stack.join("/");
                    if let Some(next) = links.get(&prefix) {
                        expansions += 1;
                        if expansions >= 40 {
                            return Err(format!("symlink cycle or too many hops at {path}"));
                        }
                        stack.pop();
                        for component in next.split('/').rev() {
                            steps.push_front(component)
                        }
                    } else if replaces(&prefix) {
                        virtual_dir.get_or_insert(stack.len());
                    } else if virtual_dir.is_none() && local_link(&prefix) {
                        return Err(format!(
                            "symlink {path} would traverse local symlink {prefix}"
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wire_compatibility_and_canonical_modes() {
        let id = "a".repeat(64);
        for mode in [REGULAR, EXECUTABLE, SYMLINK] {
            let entry = FileEntry {
                hash: id.clone(),
                mode,
            };
            assert_eq!(FileEntry::decode(&entry.encode()).unwrap(), entry);
            assert_eq!(entry.encode() == id, mode == REGULAR);
        }
        for bad in [
            "invalid".into(),
            format!("100644:{id}"),
            format!("100664:{id}"),
            format!("120000:100755:{id}"),
            id.to_uppercase(),
        ] {
            assert!(FileEntry::decode(&bad).is_err());
        }
    }
    #[test]
    fn separately_safe_relative_links_can_escape_together() {
        let links = BTreeMap::from([
            ("d/l".into(), "..".into()),
            ("x".into(), "d/l/../outside".into()),
        ]);
        assert!(check_link_graph(&links, |_| false, |_| false).is_err());
    }
}
