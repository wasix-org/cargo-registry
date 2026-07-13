//! Cross-process, crate-scoped mutation locks, held as objects in the
//! storage backend itself.
//!
//! Acquisition relies on the one primitive both backends provide atomically:
//! create-if-absent (`O_EXCL` locally — atomic on NFSv3+ and expressible as
//! a WASI `path_open` oflag, since WASIX has no file-locking APIs — and
//! `PUT If-None-Match: *` on S3). Staleness is judged by the *backend's*
//! write timestamp, so a lock holder's clock can't fake freshness.
//!
//! A lock left behind by a dead instance is stolen after `ttl`. TTL-based
//! stealing can't fully distinguish a dead holder from a stalled one, so
//! holders must call [`MutationLock::still_held`] immediately before their
//! final write, and S3 index writes are additionally ETag-fenced — together
//! these shrink the stale-steal race to a sub-millisecond window on a code
//! path (CI publishes) that sees near-zero contention.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::storage::{Expected, PutOutcome, Storage};

#[derive(Clone, Copy)]
pub struct LockConfig {
    /// Age after which an existing lock is considered abandoned and stolen.
    pub ttl: Duration,
    /// How long an acquirer waits for a held lock before giving up.
    pub acquire_timeout: Duration,
    /// Delay between acquisition attempts.
    pub poll_interval: Duration,
}

impl Default for LockConfig {
    fn default() -> Self {
        Self {
            // Mutations take milliseconds; a minute of stall means the
            // holder is gone for practical purposes.
            ttl: Duration::from_secs(60),
            acquire_timeout: Duration::from_secs(10),
            poll_interval: Duration::from_millis(250),
        }
    }
}

pub struct MutationLock<'a> {
    storage: &'a Storage,
    key: String,
    id: String,
}

fn lock_key(crate_name: &str) -> String {
    format!("locks/{}", crate_name.to_lowercase())
}

/// Attempts to acquire the mutation lock for a crate. Returns `None` when a
/// live lock is held by someone else for the whole `acquire_timeout`.
pub async fn acquire<'a>(
    storage: &'a Storage,
    crate_name: &str,
    cfg: &LockConfig,
) -> Result<Option<MutationLock<'a>>> {
    let key = lock_key(crate_name);
    let mut id_bytes = [0u8; 16];
    getrandom::fill(&mut id_bytes).context("gathering lock id randomness")?;
    let id = hex::encode(id_bytes);

    let deadline = Instant::now() + cfg.acquire_timeout;
    loop {
        match storage
            .put_versioned(&key, id.clone().into_bytes().into(), Expected::Absent)
            .await?
        {
            PutOutcome::Done => {
                return Ok(Some(MutationLock { storage, key, id }));
            }
            PutOutcome::Conflict => {
                match storage.modified_age(&key).await? {
                    Some(age) if age > cfg.ttl => {
                        // Abandoned lock: delete and go straight back to the
                        // exclusive create, which picks exactly one winner
                        // among concurrent stealers.
                        tracing::warn!(
                            "stealing abandoned lock {key} (age {}s > ttl {}s)",
                            age.as_secs(),
                            cfg.ttl.as_secs()
                        );
                        storage.delete(&key).await?;
                        continue;
                    }
                    // Live lock, or already released: wait and retry.
                    _ => {}
                }
            }
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        tokio::time::sleep(cfg.poll_interval).await;
    }
}

impl MutationLock<'_> {
    /// Re-checks that this lock is still ours. Callers verify this right
    /// before their final write: if we stalled past the TTL and someone
    /// stole the lock, we must abort rather than clobber their work.
    pub async fn still_held(&self) -> bool {
        match self.storage.get(&self.key).await {
            Ok(Some(content)) => content.as_ref() == self.id.as_bytes(),
            // Missing (stolen+released) or unreadable: assume lost.
            Ok(None) => false,
            Err(e) => {
                tracing::error!("failed to re-check lock {}: {e:#}", self.key);
                false
            }
        }
    }

    /// Releases the lock. Best-effort on two counts: on failure the lock
    /// simply expires via the TTL, and the ownership check narrows (but,
    /// without a conditional delete, cannot fully close) the window for
    /// deleting a lock that was just stolen from us.
    pub async fn release(self) {
        if self.still_held().await {
            if let Err(e) = self.storage.delete(&self.key).await {
                tracing::warn!("failed to release lock {} (will expire): {e:#}", self.key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::LocalStorage;

    fn test_storage() -> (Storage, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::Local(LocalStorage::new(dir.path().to_owned()).unwrap());
        (storage, dir)
    }

    fn fast_cfg() -> LockConfig {
        LockConfig {
            ttl: Duration::from_millis(80),
            acquire_timeout: Duration::from_millis(50),
            poll_interval: Duration::from_millis(10),
        }
    }

    #[tokio::test]
    async fn lifecycle() {
        let (storage, _dir) = test_storage();
        let cfg = fast_cfg();

        let lock = acquire(&storage, "Tokio", &cfg).await.unwrap().unwrap();
        // Crate-scoped and case-normalized.
        assert!(storage.get("locks/tokio").await.unwrap().is_some());
        assert!(lock.still_held().await);

        // A second acquirer times out while the lock is live.
        assert!(acquire(&storage, "tokio", &cfg).await.unwrap().is_none());
        // A different crate is unaffected.
        let other = acquire(&storage, "serde", &cfg).await.unwrap().unwrap();
        other.release().await;

        lock.release().await;
        assert!(storage.get("locks/tokio").await.unwrap().is_none());

        // Reacquirable after release.
        let lock = acquire(&storage, "tokio", &cfg).await.unwrap().unwrap();
        lock.release().await;
    }

    #[tokio::test]
    async fn abandoned_locks_are_stolen_and_holder_notices() {
        let (storage, _dir) = test_storage();
        let cfg = fast_cfg();

        let dead = acquire(&storage, "tokio", &cfg).await.unwrap().unwrap();
        tokio::time::sleep(cfg.ttl + Duration::from_millis(20)).await;

        // Past the TTL a new acquirer steals the lock...
        let thief = acquire(&storage, "tokio", &cfg).await.unwrap().unwrap();
        // ...the original holder can detect the loss...
        assert!(!dead.still_held().await);
        assert!(thief.still_held().await);
        // ...and its release must not remove the thief's lock.
        dead.release().await;
        assert!(thief.still_held().await);
        thief.release().await;
    }
}
