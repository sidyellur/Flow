//! Blocking, repository-scoped Flow HTTP client. No working directory required.
use std::{fmt, io::Read, net::IpAddr, time::Duration};

use anyhow::{ensure, Context, Result};
pub use flow_core;
use flow_core::*;
use reqwest::{
    blocking::{Client, RequestBuilder, Response},
    redirect::Policy as Redirects,
    Url,
};
use serde::{de::DeserializeOwned, Serialize};

const MAX_JSON_BYTES: usize = 32 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 4 * 1024 * 1024;

/// Structured server errors survive conversion to `anyhow::Error` via downcast.
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub detail: ErrorResponse,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.detail.code, self.detail.message)
    }
}

impl std::error::Error for ApiError {}

// Never reserve based on an untrusted Content-Length. Check it early, then
// enforce the same limit while reading, including chunked responses.
fn body(response: Response, limit: usize) -> Result<Vec<u8>> {
    ensure!(
        response.content_length().is_none_or(|n| n <= limit as u64),
        "Flow response exceeds {limit} bytes"
    );
    read_limited(response, limit)
}

fn read_limited(mut input: impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input.by_ref().take(limit as u64).read_to_end(&mut bytes)?;
    // Probe separately so a single extra byte cannot double a full buffer.
    ensure!(
        bytes.len() < limit || input.read(&mut [0])? == 0,
        "Flow response exceeds {limit} bytes"
    );
    Ok(bytes)
}

fn send(request: RequestBuilder) -> Result<Response> {
    let response = request
        .send()
        .context("Flow connection failed. Check FLOW_URL and the server.")?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    Err(ApiError {
        status: status.as_u16(),
        detail: serde_json::from_slice(&body(response, MAX_ERROR_BYTES)?)
            .with_context(|| format!("invalid error response ({status})"))?,
    }
    .into())
}

fn read<T: DeserializeOwned>(request: RequestBuilder) -> Result<T> {
    serde_json::from_slice(&body(send(request)?, MAX_JSON_BYTES)?)
        .context("invalid response from Flow")
}

fn direct_connection(url: &Url) -> bool {
    // A plain HTTP proxy can read bearer tokens. Always keep local traffic
    // direct, and retain environment proxies for remote HTTPS deployments.
    let host = url.host_str().unwrap_or_default().trim_end_matches('.');
    url.scheme() == "http"
        || host == "localhost"
        || host.ends_with(".localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|addr| addr.to_canonical().is_loopback())
}

pub struct Repository {
    http: Client,
    base: Url,
    token: String,
    name: String,
}

impl Repository {
    pub fn new(url: &str, token: &str, name: &str) -> Result<Self> {
        let base = Url::parse(url).context("FLOW_URL must be an absolute URL")?;
        ensure!(
            matches!(base.scheme(), "http" | "https")
                && base.query().is_none()
                && base.fragment().is_none()
                && base.username().is_empty()
                && base.password().is_none(),
            "invalid server URL"
        );
        ensure!(!token.trim().is_empty(), "FLOW_TOKEN cannot be empty");
        ensure!(validate_name(name).is_ok(), "invalid repository name");
        let mut http = Client::builder()
            .redirect(Redirects::none())
            .timeout(Duration::from_secs(180));
        if direct_connection(&base) {
            http = http.no_proxy();
        }
        Ok(Self {
            http: http.build()?,
            base,
            token: token.into(),
            name: name.into(),
        })
    }

    fn endpoint(&self, tail: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("HTTP URL")
            .pop_if_empty()
            .push("repos")
            .push(&self.name)
            .extend(tail);
        url
    }

    fn get(&self, path: &[&str]) -> RequestBuilder {
        self.http.get(self.endpoint(path)).bearer_auth(&self.token)
    }

    fn post<T: DeserializeOwned>(&self, path: &[&str], body: &impl Serialize) -> Result<T> {
        read(
            self.http
                .post(self.endpoint(path))
                .bearer_auth(&self.token)
                .json(body),
        )
    }

    pub fn init(&self) -> Result<Branch> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("HTTP URL")
            .pop_if_empty()
            .push("repos");
        read(
            self.http
                .post(url)
                .bearer_auth(&self.token)
                .json(&CreateRepo {
                    name: self.name.clone(),
                }),
        )
    }

    pub fn branches(&self) -> Result<Vec<Branch>> {
        read(self.get(&["branches"]))
    }

    pub fn create_branch(&self, branch: &CreateBranch) -> Result<Branch> {
        self.post(&["branches"], branch)
    }

    pub fn workspaces(&self) -> Result<Vec<Workspace>> {
        read(self.get(&["workspaces"]))
    }

    pub fn workspace(&self, name: &str) -> Result<Workspace> {
        read(self.get(&["workspaces", name]))
    }

    pub fn create_workspace(&self, params: &CreateWorkspace) -> Result<Workspace> {
        self.post(&["workspaces"], params)
    }

    pub fn remove_workspace(&self, name: &str, head: &str) -> Result<Workspace> {
        read(
            self.http
                .delete(self.endpoint(&["workspaces", name]))
                .bearer_auth(&self.token)
                .query(&[("head", head)]),
        )
    }

    pub fn upload(&self, bytes: Vec<u8>) -> Result<Blob> {
        read(
            self.http
                .post(self.endpoint(&["blobs"]))
                .bearer_auth(&self.token)
                .header("Content-Type", "application/octet-stream")
                .body(bytes),
        )
    }

    pub fn blob(&self, hash: &str) -> Result<Vec<u8>> {
        body(send(self.get(&["blobs", hash]))?, MAX_BLOB_BYTES)
    }

    pub fn file(&self, at: &str, path: &str) -> Result<Vec<u8>> {
        validate_path(path).map_err(anyhow::Error::msg)?;
        let mut parts = vec!["files"];
        parts.extend(path.split('/'));
        body(send(self.get(&parts).query(&[("at", at)]))?, MAX_BLOB_BYTES)
    }

    pub fn tree(&self, at: &str, path: Option<&str>) -> Result<Tree> {
        let mut request = self.get(&["tree"]).query(&[("at", at)]);
        if let Some(p) = path {
            request = request.query(&[("path", p)]);
        }
        read(request)
    }

    pub fn diff(&self, from: &str, to: &str) -> Result<Patch> {
        read(self.get(&["diff"]).query(&[("from", from), ("to", to)]))
    }

    pub fn merge_base(&self, from: &str, to: &str) -> Result<Revision> {
        read(
            self.get(&["merge-base"])
                .query(&[("from", from), ("to", to)]),
        )
    }

    pub fn history(&self, at: &str, limit: usize, path: Option<&str>) -> Result<Vec<Commit>> {
        let mut request = self
            .get(&["history"])
            .query(&[("at", at)])
            .query(&[("limit", limit)]);
        if let Some(p) = path {
            request = request.query(&[("path", p)]);
        }
        read(request)
    }

    pub fn show(&self, id: &str) -> Result<Details> {
        read(self.get(&["changesets", id]))
    }

    pub fn save(&self, input: &Save) -> Result<Revision> {
        self.post(&["changesets"], input)
    }

    pub fn submit(&self, input: &Submit) -> Result<Outcome> {
        self.post(&["submissions"], input)
    }

    pub fn sync(&self, name: &str, input: &SyncRequest) -> Result<Workspace> {
        self.post(&["workspaces", name, "sync"], input)
    }

    pub fn approve(&self, input: &Approve) -> Result<Outcome> {
        self.post(&["approvals"], input)
    }

    pub fn reviews(&self) -> Result<Vec<Review>> {
        read(self.get(&["reviews"]))
    }

    pub fn policy(&self) -> Result<Policy> {
        read(self.get(&["policy"]))
    }

    pub fn set_policy(&self, input: &Policy) -> Result<Policy> {
        read(
            self.http
                .put(self.endpoint(&["policy"]))
                .bearer_auth(&self.token)
                .json(input),
        )
    }

    pub fn add_member(&self, input: &Member) -> Result<Revision> {
        self.post(&["members"], input)
    }

    pub fn rotate_member(&self, input: &Member) -> Result<Revision> {
        validate_name(&input.name).map_err(anyhow::Error::msg)?;
        read(
            self.http
                .put(self.endpoint(&["members", &input.name]))
                .bearer_auth(&self.token)
                .json(input),
        )
    }

    pub fn revoke_member(&self, name: &str) -> Result<Revision> {
        validate_name(name).map_err(anyhow::Error::msg)?;
        read(
            self.http
                .delete(self.endpoint(&["members", name]))
                .bearer_auth(&self.token),
        )
    }

    pub fn rebuild(&self) -> Result<Revision> {
        read(
            self.http
                .post(self.endpoint(&["rebuild"]))
                .bearer_auth(&self.token),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_remote_https_can_use_environment_proxies() {
        for url in [
            "http://flow.example",
            "http://127.0.0.1",
            "https://localhost.",
            "https://dev.localhost",
            "https://127.0.0.2",
            "https://[::1]",
            "https://[::ffff:127.0.0.1]",
        ] {
            assert!(direct_connection(&Url::parse(url).unwrap()), "{url}");
        }
        assert!(!direct_connection(
            &Url::parse("https://flow.example").unwrap()
        ));
    }

    #[test]
    fn streaming_limit_accepts_exact_size_and_stops_at_one_extra_byte() {
        assert_eq!(read_limited(&b"abc"[..], 3).unwrap(), b"abc");
        assert_eq!(read_limited(&b"abc"[..], 4).unwrap(), b"abc");
        let mut input = &b"abcdef"[..];
        assert!(read_limited(&mut input, 3).is_err());
        assert_eq!(input, b"ef");
    }

    #[test]
    fn preserves_endpoint_prefix_and_encodes_file_paths() {
        let repo = Repository::new("https://flow.example/api/", "token", "demo").unwrap();
        assert_eq!(
            repo.endpoint(&["files", "docs", "hello world #1.md"])
                .as_str(),
            "https://flow.example/api/repos/demo/files/docs/hello%20world%20%231.md"
        );
    }

    #[test]
    fn refuses_invalid_scope_or_credentials() {
        assert!(Repository::new("https://flow.example", "", "demo").is_err());
        assert!(Repository::new("file:///tmp", "token", "demo").is_err());
        assert!(Repository::new("https://flow.example", "token", "..").is_err());
    }
}
