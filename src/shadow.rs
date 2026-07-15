//! Shadow limits: per-crate boundaries between fork builds and upstream.
//!
//! By default a crate with any fork builds is fully shadowed — the overlay
//! serves only fork versions, so the resolver can never pick an un-WASIX'd
//! upstream release. That is right for crates that never gained upstream
//! WASIX support, but wrong for crates that did at some version (e.g. ring
//! from 0.17): every newer upstream release would need a redundant fork
//! build.
//!
//! A shadow limit for crate `C` at version `X` means: fork builds own every
//! version below `X`; upstream versions at or above `X` are merged into the
//! served index file live from the upstream sparse index. `X` is simply the
//! first upstream release that works on WASIX. Upstream entries whose base
//! version collides with a fork build are dropped — the fork always wins.
//!
//! Limits live in one storage object (`shadow-limits.json`) so they survive
//! deploys and are shared by all instances. Both the limits document and the
//! per-crate upstream index data are cached in process with a TTL, so serving
//! a limited crate costs at most one upstream fetch per crate per hour per
//! instance.

use std::collections::{HashMap, HashSet};
use std::sync::RwLock;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use semver::Version;
use serde::Deserialize;

use crate::index::parse_index_file;
use crate::storage::Storage;

/// Storage key of the JSON document mapping crate names to shadow limits.
pub const LIMITS_KEY: &str = "shadow-limits.json";

/// How long fetched upstream index data is served before a refetch.
const UPSTREAM_TTL: Duration = Duration::from_secs(60 * 60);
/// After a failed upstream fetch, wait this long before trying again
/// (any stale cached data keeps being served in between).
const UPSTREAM_RETRY: Duration = Duration::from_secs(60);
/// How long the shadow-limits document is cached in process. Mutations
/// invalidate the local cache immediately; other instances converge within
/// this window.
const LIMITS_TTL: Duration = Duration::from_secs(60);

/// In-process caches for the shadow-limit machinery.
pub struct ShadowCache {
    limits: RwLock<Option<CachedLimits>>,
    upstream: RwLock<HashMap<String, CachedUpstream>>,
}

impl Default for ShadowCache {
    fn default() -> Self {
        Self {
            limits: RwLock::new(None),
            upstream: RwLock::new(HashMap::new()),
        }
    }
}

struct CachedLimits {
    fetched_at: Instant,
    limits: HashMap<String, Version>,
}

#[derive(Clone)]
struct CachedUpstream {
    /// When `entries` was successfully fetched; `None` = never succeeded.
    data_at: Option<Instant>,
    last_attempt: Instant,
    entries: std::sync::Arc<Vec<UpstreamEntry>>,
}

/// One upstream index line, kept verbatim so unknown fields (`v`,
/// `features2`, ...) survive the round trip.
pub struct UpstreamEntry {
    pub vers: Version,
    pub raw: String,
}

/// Reads the shadow-limits document from storage. Missing = no limits.
pub async fn load_limits(storage: &Storage) -> Result<HashMap<String, Version>> {
    match storage.get(LIMITS_KEY).await? {
        None => Ok(HashMap::new()),
        Some(data) => serde_json::from_slice(&data).context("parsing shadow-limits.json"),
    }
}

/// Validates a shadow-limit version: plain releases only.
pub fn validate_limit(limit: &Version) -> Result<()> {
    if !limit.build.is_empty() {
        bail!("shadow limits must not carry build metadata (got `{limit}`)");
    }
    Ok(())
}

impl ShadowCache {
    /// The shadow limit configured for `name`, if any (cached).
    pub async fn limit_for(&self, storage: &Storage, name: &str) -> Option<Version> {
        {
            let cached = self.limits.read().unwrap();
            if let Some(c) = cached.as_ref() {
                if c.fetched_at.elapsed() < LIMITS_TTL {
                    return c.limits.get(name).cloned();
                }
            }
        }
        let limits = match load_limits(storage).await {
            Ok(limits) => limits,
            Err(e) => {
                tracing::warn!("reading {LIMITS_KEY}: {e:#}; treating as no limits");
                HashMap::new()
            }
        };
        let hit = limits.get(name).cloned();
        *self.limits.write().unwrap() = Some(CachedLimits {
            fetched_at: Instant::now(),
            limits,
        });
        hit
    }

    /// Drops the cached limits document (called after a mutation so the
    /// change is visible immediately on this instance).
    pub fn invalidate_limits(&self) {
        *self.limits.write().unwrap() = None;
    }

    /// The upstream index entries for `name`, fetched at most once per
    /// [`UPSTREAM_TTL`]. Returns `None` when nothing is known (fetch failed
    /// and no stale data exists) — the caller then serves fork builds only.
    pub async fn upstream_entries(
        &self,
        client: &reqwest::Client,
        index_base: &str,
        name: &str,
        path: &str,
    ) -> Option<std::sync::Arc<Vec<UpstreamEntry>>> {
        {
            let map = self.upstream.read().unwrap();
            if let Some(c) = map.get(name) {
                let fresh = c.data_at.is_some_and(|t| t.elapsed() < UPSTREAM_TTL);
                let backing_off = c.last_attempt.elapsed() < UPSTREAM_RETRY;
                if fresh || backing_off {
                    return c.data_at.is_some().then(|| c.entries.clone());
                }
            }
        }
        match fetch_upstream(client, index_base, path).await {
            Ok(entries) => {
                let entries = std::sync::Arc::new(entries);
                self.upstream.write().unwrap().insert(
                    name.to_owned(),
                    CachedUpstream {
                        data_at: Some(Instant::now()),
                        last_attempt: Instant::now(),
                        entries: entries.clone(),
                    },
                );
                Some(entries)
            }
            Err(e) => {
                tracing::warn!("fetching upstream index for {name}: {e:#}");
                let mut map = self.upstream.write().unwrap();
                let cached = map
                    .entry(name.to_owned())
                    .or_insert_with(|| CachedUpstream {
                        data_at: None,
                        last_attempt: Instant::now(),
                        entries: std::sync::Arc::new(Vec::new()),
                    });
                cached.last_attempt = Instant::now();
                cached.data_at.is_some().then(|| cached.entries.clone())
            }
        }
    }
}

async fn fetch_upstream(
    client: &reqwest::Client,
    index_base: &str,
    path: &str,
) -> Result<Vec<UpstreamEntry>> {
    let url = format!("{index_base}/{path}");
    let resp = client.get(&url).send().await.context("upstream request")?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        // Not on crates.io at all: nothing to merge.
        return Ok(Vec::new());
    }
    if !resp.status().is_success() {
        bail!("upstream index returned {} for {url}", resp.status());
    }
    let body = resp.text().await.context("reading upstream index body")?;

    #[derive(Deserialize)]
    struct Probe {
        vers: Version,
    }
    let mut entries = Vec::new();
    for line in body.lines().filter(|l| !l.trim().is_empty()) {
        match serde_json::from_str::<Probe>(line) {
            Ok(p) => entries.push(UpstreamEntry {
                vers: p.vers,
                raw: line.to_owned(),
            }),
            Err(e) => tracing::warn!("skipping unparsable upstream index line: {e:#}"),
        }
    }
    Ok(entries)
}

/// Appends the upstream entries at or above `limit` to a local index file,
/// skipping upstream versions whose base version already has a fork build.
pub fn merge_index(local: &[u8], limit: &Version, upstream: &[UpstreamEntry]) -> Vec<u8> {
    fn base(v: &Version) -> (u64, u64, u64, semver::Prerelease) {
        (v.major, v.minor, v.patch, v.pre.clone())
    }

    let fork_bases: HashSet<_> = match parse_index_file(local) {
        Ok(entries) => entries.iter().map(|e| base(&e.vers)).collect(),
        Err(e) => {
            tracing::error!("parsing local index during shadow merge: {e:#}");
            return local.to_vec();
        }
    };

    let mut out = local.to_vec();
    if !out.is_empty() && !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    for entry in upstream {
        if entry.vers >= *limit && !fork_bases.contains(&base(&entry.vers)) {
            out.extend_from_slice(entry.raw.as_bytes());
            out.push(b'\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upstream(pairs: &[(&str, &str)]) -> Vec<UpstreamEntry> {
        pairs
            .iter()
            .map(|(v, raw)| UpstreamEntry {
                vers: v.parse().unwrap(),
                raw: raw.to_string(),
            })
            .collect()
    }

    #[test]
    fn merge_filters_below_limit_and_fork_collisions() {
        let local = concat!(
            r#"{"name":"ring","vers":"0.16.20+wasix.1","deps":[],"cksum":"00","features":{},"yanked":false}"#,
            "\n",
            r#"{"name":"ring","vers":"0.17.14+wasix.1","deps":[],"cksum":"11","features":{},"yanked":false}"#,
            "\n",
        );
        let up = upstream(&[
            ("0.16.19", "u-0.16.19"), // below limit: shadowed
            ("0.17.0", "u-0.17.0"),   // at limit (first good upstream): merged
            ("0.17.14", "u-0.17.14"), // base collides with fork build: dropped
            ("0.17.15", "u-0.17.15"), // above limit: merged
            ("0.18.0", "u-0.18.0"),   // above limit: merged
        ]);
        let limit: Version = "0.17.0".parse().unwrap();
        let merged = String::from_utf8(merge_index(local.as_bytes(), &limit, &up)).unwrap();
        let lines: Vec<&str> = merged.lines().collect();
        assert_eq!(lines.len(), 5, "{merged}");
        assert!(
            lines[2] == "u-0.17.0" && lines[3] == "u-0.17.15" && lines[4] == "u-0.18.0",
            "{merged}"
        );
    }

    #[test]
    fn limit_validation_rejects_build_metadata() {
        assert!(validate_limit(&"1.2.3".parse().unwrap()).is_ok());
        assert!(validate_limit(&"1.2.3+wasix.1".parse().unwrap()).is_err());
    }
}
