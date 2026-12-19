use anyhow::{ensure, Context, Result};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use tokio::task::spawn_blocking;

pub const MAX_BLOB_BYTES: usize = 128 * 1024 * 1024;

/// Use a private server-owned directory on a filesystem supporting atomic hard
/// links and fsync. No user-supplied path component ever reaches the filesystem.
#[derive(Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { root: dir }
    }

    fn path(&self, repo: &str, hash: &str) -> Result<PathBuf> {
        ensure!(
            hash.len() == 64
                && hash
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
            "invalid blob hash"
        );
        Ok(self
            .root
            .join(blake3::hash(repo.as_bytes()).to_hex().as_str())
            .join(&hash[..2])
            .join(hash))
    }

    /// Return the digest only after the file and its directory entries are
    /// durable. Retrying an interrupted database transaction reuses this object.
    pub async fn put(&self, repo: &str, data: Vec<u8>) -> Result<String> {
        ensure!(data.len() <= MAX_BLOB_BYTES, "blob exceeds 128 MiB limit");
        let store = self.clone();
        let repo = repo.to_owned();
        spawn_blocking(move || {
            let hash = blake3::hash(&data).to_hex().to_string();
            let path = store.path(&repo, &hash)?;
            let dir = path.parent().unwrap();
            if path.try_exists()? {
                // A retry shouldn't need room on disk for a second copy.
                drop(data);
                read_verified(&path, &hash)?;
            } else {
                fs::create_dir_all(dir)?;
                let mut tmp = tempfile::Builder::new()
                    .prefix(".upload-")
                    .tempfile_in(dir)?;
                zstd::stream::copy_encode(data.as_slice(), tmp.as_file_mut(), 3)?;
                drop(data);
                tmp.as_file().sync_all()?;

                // Another uploader may have published between the initial
                // existence check and this atomic no-replace operation.
                match tmp.persist_noclobber(&path) {
                    Ok(_) => (),
                    Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                        read_verified(&path, &hash)?;
                    }
                    Err(e) => return Err(e.error.into()),
                }
            }
            // Include the repository, store and their parent: a concurrent
            // uploader could have only just created one of those directories.
            for parent in dir.ancestors().take(4) {
                let parent = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                File::open(parent)?.sync_all()?;
            }
            Ok(hash)
        })
        .await?
    }

    pub async fn get(&self, repo: &str, hash: &str) -> Result<Vec<u8>> {
        let path = self.path(repo, hash)?;
        let hash = hash.to_owned();
        spawn_blocking(move || read_verified(&path, &hash)).await?
    }

    pub async fn compressed_size(&self, repo: &str, hash: &str) -> Result<u64> {
        Ok(tokio::fs::metadata(self.path(repo, hash)?).await?.len())
    }
}

fn read_verified(path: &Path, hash: &str) -> Result<Vec<u8>> {
    let file = File::open(path).context("opening blob")?;
    let mut bytes = Vec::new();
    zstd::stream::Decoder::new(file)?
        .take(MAX_BLOB_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BLOB_BYTES, "oversized blob");
    ensure!(
        blake3::hash(&bytes).to_hex().as_str() == hash,
        "blob integrity failure"
    );
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn files_survive_reopen_and_reject_corruption() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path().into());
        let bytes = vec![0xff; 128 * 1024];
        let hash = store.put("repo", bytes.clone()).await?;
        assert_eq!(hash, blake3::hash(&bytes).to_hex().to_string());
        assert!(store.compressed_size("repo", &hash).await? < bytes.len() as u64);
        let reopened = Store::new(dir.path().into());
        assert_eq!(reopened.get("repo", &hash).await?, bytes);
        assert!(store.get("other", &hash).await.is_err());
        assert!(store.get("repo", &"../".repeat(30)).await.is_err());

        let other = zstd::stream::encode_all(b"wrong bytes".as_slice(), 1)?;
        fs::write(store.path("repo", &hash)?, other)?;
        assert!(store.get("repo", &hash).await.is_err());
        assert!(store.put("repo", bytes).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn racing_uploads_publish_only_one_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path().into());
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..32 {
            let store = store.clone();
            tasks.spawn(async move { store.put("repo", vec![]).await });
        }
        let expected = blake3::hash(b"").to_hex().to_string();
        while let Some(result) = tasks.join_next().await {
            assert_eq!(result??, expected);
        }
        assert!(store.get("repo", &expected).await?.is_empty());
        let path = store.path("repo", &expected)?;
        assert_eq!(fs::read_dir(path.parent().unwrap())?.count(), 1);
        Ok(())
    }
}
