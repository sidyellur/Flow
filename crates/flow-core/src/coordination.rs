//! Authenticated agent delegation and advisory workspace activity.

use serde::{Deserialize, Serialize};

// No Debug implementation. The token is a secret supplied once by the owner.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DelegateAgent {
    pub name: String,
    pub role: String,
    pub token: String,
    /// Optional delegated credential lifetime in seconds (default 24 hours).
    pub ttl_seconds: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Agent {
    pub name: String,
    /// Absent for agents registered without delegation.
    pub owner: Option<String>,
    /// Effective role after applying the owner's current access.
    pub role: String,
    pub active: bool,
    /// Unix seconds, rounded up. Service accounts have no automatic deadline.
    pub expires_at: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Touch {
    pub path: String,
    /// One-based, inclusive line numbers in the workspace base revision.
    pub lines: Option<[u32; 2]>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Heartbeat {
    pub workspace: String,
    pub task: String,
    pub paths: Vec<Touch>,
    pub ttl_seconds: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Activity {
    pub actor: String,
    pub owner: Option<String>,
    pub workspace: String,
    pub task: String,
    pub branch: String,
    pub base: String,
    pub head: String,
    pub paths: Vec<Touch>,
    /// Expiration time in Unix seconds, rounded up.
    pub expires_at: i64,
    pub overlaps: Vec<Overlap>,
    /// True when additional overlap hints were omitted.
    pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Overlap {
    pub workspace: String,
    pub actor: String,
    pub path: String,
    pub other_path: String,
}
