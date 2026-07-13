use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};

/// How a stored crate file should be delivered to the client.
pub enum CrateDelivery {
    /// Serve the bytes directly (local backend).
    Bytes(Bytes),
    /// Redirect the client to a presigned URL (S3 backend).
    Redirect(String),
}

pub enum Storage {
    Local(LocalStorage),
    S3(S3Storage),
}

impl Storage {
    pub async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        match self {
            Storage::Local(s) => s.get(key).await,
            Storage::S3(s) => s.get(key).await,
        }
    }

    pub async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        match self {
            Storage::Local(s) => s.put(key, data).await,
            Storage::S3(s) => s.put(key, data).await,
        }
    }

    /// Fetch a crate file for download, choosing the delivery mechanism
    /// appropriate for the backend. Returns `None` if the key doesn't exist.
    pub async fn deliver_crate(&self, key: &str) -> Result<Option<CrateDelivery>> {
        match self {
            Storage::Local(s) => Ok(s.get(key).await?.map(CrateDelivery::Bytes)),
            Storage::S3(s) => s.presigned_get(key).await,
        }
    }
}

pub struct LocalStorage {
    root: PathBuf,
}

impl LocalStorage {
    pub fn new(root: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&root)
            .with_context(|| format!("creating storage root {}", root.display()))?;
        Ok(Self { root })
    }

    fn resolve(&self, key: &str) -> Result<PathBuf> {
        let rel = Path::new(key);
        if rel
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            bail!("invalid storage key: {key:?}");
        }
        Ok(self.root.join(rel))
    }

    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        let path = self.resolve(key)?;
        match tokio::fs::read(&path).await {
            Ok(data) => Ok(Some(data.into())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        let path = self.resolve(key)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        // Write to a temp file and rename so concurrent readers never see a
        // partially written index file.
        let tmp = path.with_extension("tmp");
        tokio::fs::write(&tmp, &data)
            .await
            .with_context(|| format!("writing {}", tmp.display()))?;
        tokio::fs::rename(&tmp, &path).await?;
        Ok(())
    }
}

pub struct S3Storage {
    bucket: Bucket,
    credentials: Credentials,
    client: reqwest::Client,
}

const PRESIGN_TTL: Duration = Duration::from_secs(600);

impl S3Storage {
    pub fn new(
        endpoint: &str,
        region: &str,
        bucket: &str,
        access_key: &str,
        secret_key: &str,
    ) -> Result<Self> {
        let bucket = Bucket::new(
            endpoint.parse().context("invalid S3 endpoint URL")?,
            UrlStyle::Path,
            bucket.to_owned(),
            region.to_owned(),
        )
        .context("invalid S3 bucket config")?;
        Ok(Self {
            bucket,
            credentials: Credentials::new(access_key, secret_key),
            client: reqwest::Client::new(),
        })
    }

    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        let url = self
            .bucket
            .get_object(Some(&self.credentials), key)
            .sign(PRESIGN_TTL);
        let resp = self.client.get(url).send().await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let resp = resp.error_for_status()?;
        Ok(Some(resp.bytes().await?))
    }

    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        let url = self
            .bucket
            .put_object(Some(&self.credentials), key)
            .sign(PRESIGN_TTL);
        self.client
            .put(url)
            .body(data)
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    async fn presigned_get(&self, key: &str) -> Result<Option<CrateDelivery>> {
        let head = self
            .bucket
            .head_object(Some(&self.credentials), key)
            .sign(PRESIGN_TTL);
        let resp = self.client.head(head).send().await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        resp.error_for_status()?;
        let url = self
            .bucket
            .get_object(Some(&self.credentials), key)
            .sign(PRESIGN_TTL);
        Ok(Some(CrateDelivery::Redirect(url.to_string())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_storage_rejects_non_normal_keys() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::Local(LocalStorage::new(dir.path().to_owned()).unwrap());
        // ("a/./b" is absent: Path::components() normalizes mid-path `./`
        // away, so it stays inside the root and is allowed.)
        for key in ["../evil", "/etc/passwd", "a/../../b", "..", "./a"] {
            assert!(storage.get(key).await.is_err(), "get accepted {key:?}");
            assert!(
                storage.put(key, Bytes::from_static(b"x")).await.is_err(),
                "put accepted {key:?}"
            );
        }
        // Nothing escaped or landed in the root.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn local_storage_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::Local(LocalStorage::new(dir.path().to_owned()).unwrap());
        assert!(storage.get("index/to/ki/tokio").await.unwrap().is_none());
        storage
            .put("crates/x/x-1.0.0+wasix.1.crate", Bytes::from_static(b"data"))
            .await
            .unwrap();
        assert_eq!(
            &storage.get("crates/x/x-1.0.0+wasix.1.crate").await.unwrap().unwrap()[..],
            b"data"
        );
        assert!(dir.path().join("crates/x/x-1.0.0+wasix.1.crate").is_file());
        match storage
            .deliver_crate("crates/x/x-1.0.0+wasix.1.crate")
            .await
            .unwrap()
            .unwrap()
        {
            CrateDelivery::Bytes(b) => assert_eq!(&b[..], b"data"),
            CrateDelivery::Redirect(_) => panic!("local backend must deliver bytes"),
        }
    }
}
