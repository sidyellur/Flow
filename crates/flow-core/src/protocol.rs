//! Wire types shared by HTTP clients and the server.
//! Reject unexpected request fields to catch misspelled guards before mutation.

use crate::Patch;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct ErrorResponse {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub conflicts: Vec<Conflict>,
}

impl ErrorResponse {
    pub fn ambiguous_base() -> Self {
        Self {
            code: "ambiguous_base".into(),
            message: "Multiple merge bases. Identical trees can sync or submit directly. For differing trees, reapply the intended changes in a fresh workspace.".into(),
            retryable: false,
            conflicts: vec![],
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Conflict {
    pub path: String,
    pub kind: String,
    /// Blob hashes. Absent means the file does not exist on that side.
    pub base: Option<String>,
    pub ours: Option<String>,
    pub theirs: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CreateRepo {
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Branch {
    pub name: String,
    pub head: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CreateBranch {
    pub name: String,
    pub at: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Workspace {
    pub name: String,
    pub owner: String,
    pub branch: String,
    pub base: String,
    pub head: String,
    pub paths: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CreateWorkspace {
    pub name: String,
    pub branch: String,
    pub at: Option<String>,
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Blob {
    pub hash: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Revision {
    pub id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Commit {
    pub id: String,
    pub parents: Vec<String>,
    pub author: String,
    pub author_type: String,
    pub message: String,
    pub timestamp: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Details {
    pub commit: Commit,
    pub changes: Patch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Checkpoint>,
}

/// Client-supplied snapshot label. The local ID cannot identify or authorize a server revision.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CheckpointRequest {
    pub local_id: String,
    pub task: String,
}

/// Durable origin of one saved snapshot. The server supplies all identity fields.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Checkpoint {
    pub repo: String,
    pub revision: String,
    pub local_id: String,
    pub workspace: String,
    /// Human responsible for the authenticated author, if known.
    pub owner: Option<String>,
    pub author: String,
    pub task: String,
    /// Server workspace base at checkpoint time.
    pub base: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Save {
    pub workspace: String,
    pub expected_head: String,
    pub message: String,
    pub changes: Patch,
    pub key: String,
    // Preserve the exact request fingerprint of legacy saves and retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<CheckpointRequest>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Submit {
    pub workspace: String,
    pub expected_head: String,
    pub target: String,
    pub key: String,
    pub expected_target: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Outcome {
    pub status: String,
    pub head: String,
    pub candidate: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Review {
    pub candidate: String,
    pub target: String,
    pub expected: String,
    pub requester: String,
    /// True when the target has moved since this candidate was prepared.
    pub stale: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SyncRequest {
    pub expected_head: String,
    pub at: String,
    pub key: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Approve {
    pub candidate: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub review: bool,
    pub blocked_paths: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Member {
    pub name: String,
    pub role: String,
    /// Defaults to agent at creation. Rotation preserves the original type.
    pub actor_type: Option<String>,
    pub token: String,
}

impl std::fmt::Debug for Member {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Member")
            .field("name", &self.name)
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_save_fingerprints_and_details_are_unchanged() {
        let save =
            r#"{"workspace":"w","expected_head":"r","message":"m","changes":{"f":null},"key":"k"}"#;
        let parsed: Save = serde_json::from_str(save).unwrap();
        assert_eq!(parsed.checkpoint, None);
        assert_eq!(serde_json::to_string(&parsed).unwrap(), save);

        let details = r#"{"commit":{"id":"r","parents":[],"author":"a","author_type":"human","message":"m","timestamp":"t"},"changes":{}}"#;
        let parsed: Details = serde_json::from_str(details).unwrap();
        assert_eq!(parsed.checkpoint, None);
        assert_eq!(serde_json::to_string(&parsed).unwrap(), details);
    }

    #[test]
    fn invalid_request_fields_never_silently_disappear() {
        let json = r#"{"workspace":"w","expected_head":"r","target":"main","key":"k","expect_target":"base"}"#;
        assert!(serde_json::from_str::<Submit>(json).is_err());
    }

    #[test]
    fn workspace_defaults_to_current_branch_and_all_paths() {
        let w: CreateWorkspace = serde_json::from_str(r#"{"name":"w","branch":"main"}"#).unwrap();
        assert_eq!(w.at, None);
        assert!(w.paths.is_empty());
    }

    #[test]
    fn patches_distinguish_explicit_removals_from_untouched_paths() {
        let json = r#"{"a":"blob","b":null}"#;
        let patch: Patch = serde_json::from_str(json).unwrap();
        assert_eq!(patch["a"].as_deref(), Some("blob"));
        assert_eq!(patch.get("b"), Some(&None));
        assert_eq!(patch.get("c"), None);
        assert_eq!(serde_json::to_string(&patch).unwrap(), json);
    }
}
