//! Immutable file contents and a derived, copy-on-write directory index.
//! The caller owns the transaction that publishes a changeset and its root.
mod blobs;
mod directories;

pub use blobs::{Store, MAX_BLOB_BYTES};
pub use directories::{apply, apply_save, diff, intersecting_diff, lookup, splice, tree};
