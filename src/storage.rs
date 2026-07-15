use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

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

/// Opaque version of a stored object, used for conditional writes.
/// S3 backends use the ETag; the local backend has no equivalent.
pub type ObjectVersion = String;

/// Precondition for `put_versioned`.
pub enum Expected {
    /// Unconditional write.
    Any,
    /// The object must not exist yet. Atomic on both backends: O_EXCL create
    /// locally (a WASI `path_open` oflag — no file-locking API involved,
    /// which WASIX doesn't have), `If-None-Match: *` on S3.
    Absent,
    /// The object must still be at this version. Enforced on S3 via
    /// `If-Match`; the local backend cannot enforce it (NFS has no
    /// compare-and-swap) and treats it as `Any` — callers must hold the
    /// mutation lock, which is the primary guard there.
    Version(ObjectVersion),
}

pub enum PutOutcome {
    Done,
    /// The precondition failed: the object already exists (`Absent`) or was
    /// concurrently modified (`Version`).
    Conflict,
}

pub enum Storage {
    Local(LocalStorage),
    S3(S3Storage),
}

impl Storage {
    pub async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        Ok(self.get_versioned(key).await?.map(|(data, _)| data))
    }

    pub async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        match self.put_versioned(key, data, Expected::Any).await? {
            PutOutcome::Done => Ok(()),
            PutOutcome::Conflict => unreachable!("unconditional put cannot conflict"),
        }
    }

    /// Fetches an object along with its version (S3 ETag; `None` locally).
    pub async fn get_versioned(&self, key: &str) -> Result<Option<(Bytes, Option<ObjectVersion>)>> {
        match self {
            Storage::Local(s) => Ok(s.get(key).await?.map(|d| (d, None))),
            Storage::S3(s) => s.get_versioned(key).await,
        }
    }

    /// Writes an object subject to a precondition; see [`Expected`].
    pub async fn put_versioned(
        &self,
        key: &str,
        data: Bytes,
        expected: Expected,
    ) -> Result<PutOutcome> {
        match self {
            Storage::Local(s) => s.put_versioned(key, data, expected).await,
            Storage::S3(s) => s.put_versioned(key, data, expected).await,
        }
    }

    /// Deletes an object. Deleting a missing object is not an error.
    pub async fn delete(&self, key: &str) -> Result<()> {
        match self {
            Storage::Local(s) => s.delete(key).await,
            Storage::S3(s) => s.delete(key).await,
        }
    }

    /// Time since the object was last written (file mtime / S3
    /// `Last-Modified`), or `None` if it doesn't exist. Backend-clock based,
    /// so it can't be fooled by a stale writer's clock.
    pub async fn modified_age(&self, key: &str) -> Result<Option<Duration>> {
        match self {
            Storage::Local(s) => s.modified_age(key).await,
            Storage::S3(s) => s.modified_age(key).await,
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

    /// All keys under `prefix` (a directory-like prefix ending in `/`),
    /// in unspecified order. A missing prefix yields an empty list.
    pub async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        match self {
            Storage::Local(s) => s.list(prefix).await,
            Storage::S3(s) => s.list(prefix).await,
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
        if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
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

    async fn put_versioned(
        &self,
        key: &str,
        data: Bytes,
        expected: Expected,
    ) -> Result<PutOutcome> {
        let path = self.resolve(key)?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        match expected {
            // `Version` can't be enforced on a plain (possibly NFS)
            // filesystem; the mutation lock is the guard on this backend.
            Expected::Any | Expected::Version(_) => {
                // Write to a temp file and rename so concurrent readers never
                // see a partially written index file.
                let tmp = path.with_extension("tmp");
                tokio::fs::write(&tmp, &data)
                    .await
                    .with_context(|| format!("writing {}", tmp.display()))?;
                tokio::fs::rename(&tmp, &path).await?;
                Ok(PutOutcome::Done)
            }
            Expected::Absent => {
                // O_EXCL create: atomic on NFSv3+ and expressible in WASIX
                // (path_open `excl` oflag) — no file-locking API needed.
                use tokio::io::AsyncWriteExt;
                let mut file = match tokio::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .await
                {
                    Ok(f) => f,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        return Ok(PutOutcome::Conflict)
                    }
                    Err(e) => {
                        // Wasmer's FS layer (observed on 7.2.0) reports EPERM
                        // instead of EEXIST when two exclusive creates collide
                        // in flight. Disambiguate by checking whether the
                        // winner's file is there now.
                        if tokio::fs::try_exists(&path).await.unwrap_or(false) {
                            return Ok(PutOutcome::Conflict);
                        }
                        return Err(e).with_context(|| format!("creating {}", path.display()));
                    }
                };
                file.write_all(&data).await?;
                file.flush().await?;
                Ok(PutOutcome::Done)
            }
        }
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let path = self.resolve(key)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("deleting {}", path.display())),
        }
    }

    async fn modified_age(&self, key: &str) -> Result<Option<Duration>> {
        let path = self.resolve(key)?;
        let mtime = match tokio::fs::metadata(&path).await {
            Ok(meta) => meta.modified()?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
        };
        // A file modified "in the future" (clock skew) counts as fresh.
        Ok(Some(
            SystemTime::now()
                .duration_since(mtime)
                .unwrap_or(Duration::ZERO),
        ))
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let root = self.resolve(prefix.trim_end_matches('/'))?;
        let mut keys = Vec::new();
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            let mut entries = match tokio::fs::read_dir(&dir).await {
                Ok(e) => e,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("listing {}", dir.display())),
            };
            while let Some(entry) = entries.next_entry().await? {
                let path = entry.path();
                if entry.file_type().await?.is_dir() {
                    stack.push(path);
                } else if path.extension().is_none_or(|e| e != "tmp") {
                    // (.tmp files are in-flight writes; see put_versioned.)
                    let rel = path
                        .strip_prefix(&self.root)
                        .expect("listed path is under the root");
                    keys.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        Ok(keys)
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
        // No idle connection pooling: reusing a keep-alive connection the
        // server has meanwhile closed surfaces as "connection closed before
        // message completed". A blind retry isn't safe here — a retried
        // conditional PUT whose first attempt actually committed would
        // misreport Conflict — and registry S3 traffic is far too low for
        // per-request connection setup to matter.
        let client = reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .build()
            .context("building S3 HTTP client")?;
        Ok(Self {
            bucket,
            credentials: Credentials::new(access_key, secret_key),
            client,
        })
    }

    async fn get_versioned(&self, key: &str) -> Result<Option<(Bytes, Option<ObjectVersion>)>> {
        let url = self
            .bucket
            .get_object(Some(&self.credentials), key)
            .sign(PRESIGN_TTL);
        let resp = self.client.get(url).send().await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let resp = resp.error_for_status()?;
        // Keep the ETag exactly as served (including quotes) so it can be
        // echoed back verbatim in an If-Match precondition.
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        Ok(Some((resp.bytes().await?, etag)))
    }

    async fn put_versioned(
        &self,
        key: &str,
        data: Bytes,
        expected: Expected,
    ) -> Result<PutOutcome> {
        let mut action = self.bucket.put_object(Some(&self.credentials), key);
        let precondition: Option<(&str, String)> = match &expected {
            Expected::Any => None,
            Expected::Absent => Some(("if-none-match", "*".to_owned())),
            Expected::Version(etag) => Some(("if-match", etag.clone())),
        };
        if let Some((name, value)) = &precondition {
            action.headers_mut().insert(*name, value.as_str());
        }
        let url = action.sign(PRESIGN_TTL);
        let mut req = self.client.put(url).body(data);
        if let Some((name, value)) = &precondition {
            req = req.header(*name, value);
        }
        let resp = req.send().await?;
        // AWS returns 412 for failed preconditions; 409 can occur on
        // concurrent conditional writes to the same key.
        if matches!(expected, Expected::Absent | Expected::Version(_))
            && matches!(resp.status().as_u16(), 412 | 409)
        {
            return Ok(PutOutcome::Conflict);
        }
        resp.error_for_status()?;
        Ok(PutOutcome::Done)
    }

    async fn delete(&self, key: &str) -> Result<()> {
        let url = self
            .bucket
            .delete_object(Some(&self.credentials), key)
            .sign(PRESIGN_TTL);
        self.client.delete(url).send().await?.error_for_status()?;
        Ok(())
    }

    async fn modified_age(&self, key: &str) -> Result<Option<Duration>> {
        let url = self
            .bucket
            .head_object(Some(&self.credentials), key)
            .sign(PRESIGN_TTL);
        let resp = self.client.head(url).send().await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let resp = resp.error_for_status()?;
        let modified = resp
            .headers()
            .get(reqwest::header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| httpdate::parse_http_date(v).ok())
            .context("S3 HEAD response missing/invalid Last-Modified")?;
        Ok(Some(
            SystemTime::now()
                .duration_since(modified)
                .unwrap_or(Duration::ZERO),
        ))
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let mut keys = Vec::new();
        let mut continuation: Option<String> = None;
        loop {
            let mut action = self.bucket.list_objects_v2(Some(&self.credentials));
            action.with_prefix(prefix);
            if let Some(token) = &continuation {
                action.with_continuation_token(token);
            }
            let url = action.sign(PRESIGN_TTL);
            let body = self
                .client
                .get(url)
                .send()
                .await?
                .error_for_status()?
                .text()
                .await?;
            let parsed = rusty_s3::actions::ListObjectsV2::parse_response(&body)
                .context("parsing ListObjectsV2 response")?;
            keys.extend(parsed.contents.into_iter().map(|c| c.key));
            match parsed.next_continuation_token {
                Some(token) => continuation = Some(token),
                None => return Ok(keys),
            }
        }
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
    async fn local_conditional_writes_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::Local(LocalStorage::new(dir.path().to_owned()).unwrap());

        // Absent: first exclusive create wins, second conflicts.
        assert!(matches!(
            storage
                .put_versioned("locks/tokio", Bytes::from_static(b"a"), Expected::Absent)
                .await
                .unwrap(),
            PutOutcome::Done
        ));
        assert!(matches!(
            storage
                .put_versioned("locks/tokio", Bytes::from_static(b"b"), Expected::Absent)
                .await
                .unwrap(),
            PutOutcome::Conflict
        ));
        // The conflicting write didn't touch the content.
        assert_eq!(
            &storage.get("locks/tokio").await.unwrap().unwrap()[..],
            b"a"
        );

        // modified_age: fresh file ≈ 0, missing file = None.
        let age = storage.modified_age("locks/tokio").await.unwrap().unwrap();
        assert!(age < Duration::from_secs(5), "{age:?}");
        assert!(storage.modified_age("locks/other").await.unwrap().is_none());

        // delete is idempotent.
        storage.delete("locks/tokio").await.unwrap();
        assert!(storage.get("locks/tokio").await.unwrap().is_none());
        storage.delete("locks/tokio").await.unwrap();

        // Local backend has no version tokens.
        storage.put("k", Bytes::from_static(b"v")).await.unwrap();
        let (_, version) = storage.get_versioned("k").await.unwrap().unwrap();
        assert!(version.is_none());
    }

    #[tokio::test]
    async fn local_storage_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::Local(LocalStorage::new(dir.path().to_owned()).unwrap());
        assert!(storage.get("index/to/ki/tokio").await.unwrap().is_none());
        storage
            .put(
                "crates/x/x-1.0.0+wasix.1.crate",
                Bytes::from_static(b"data"),
            )
            .await
            .unwrap();
        assert_eq!(
            &storage
                .get("crates/x/x-1.0.0+wasix.1.crate")
                .await
                .unwrap()
                .unwrap()[..],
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
