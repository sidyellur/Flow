//! Deterministic versioning primitives and shared protocol types.

use std::collections::BTreeMap;

/// Maximum uncompressed file size in the v1 protocol.
pub const MAX_BLOB_BYTES: usize = 128 * 1024 * 1024;

/// File paths mapped to content hashes at a single revision.
pub type Tree = BTreeMap<String, String>;
/// Missing paths are untouched. A null value explicitly removes a file.
pub type Patch = BTreeMap<String, Option<String>>;

mod merge;
mod validation;

pub use merge::{merge_bytes, path_collisions};
pub use validation::{
    validate_name, validate_path, validate_policy, MAX_COMPONENT_BYTES, MAX_PATH_BYTES,
    MAX_PATH_DEPTH,
};

mod protocol;
pub use protocol::*;
