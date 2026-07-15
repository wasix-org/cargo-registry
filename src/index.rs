use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use semver::Version;
use serde::{Deserialize, Serialize};

/// One line of a sparse-index file, as consumed by cargo.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexEntry {
    pub name: String,
    pub vers: Version,
    pub deps: Vec<IndexDep>,
    pub cksum: String,
    pub features: BTreeMap<String, Vec<String>>,
    pub yanked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rust_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexDep {
    pub name: String,
    pub req: String,
    pub features: Vec<String>,
    pub optional: bool,
    pub default_features: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
}

pub fn valid_crate_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Relative index path for a crate name, per the registry index layout
/// (`1/a`, `2/ab`, `3/a/abc`, `ab/cd/abcd...`). Lowercased, as cargo requests.
pub fn index_rel_path(name: &str) -> String {
    let lower = name.to_lowercase();
    match lower.len() {
        1 => format!("1/{lower}"),
        2 => format!("2/{lower}"),
        3 => format!("3/{}/{lower}", &lower[..1]),
        _ => format!("{}/{}/{lower}", &lower[..2], &lower[2..4]),
    }
}

/// Validates that a request path (without leading slash) has the shape of a
/// sparse-index entry path, so unrelated requests get a 404 instead of a
/// redirect to crates.io.
pub fn is_index_path(path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    let name = match segments.last() {
        Some(name) => *name,
        None => return false,
    };
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        || name.is_empty()
    {
        return false;
    }
    let lower = name.to_lowercase();
    match segments.as_slice() {
        ["1", n] => n.len() == 1,
        ["2", n] => n.len() == 2,
        ["3", c, n] => n.len() == 3 && *c == &lower[..1],
        [a, b, n] => n.len() >= 4 && *a == &lower[..2] && *b == &lower[2..4],
        _ => false,
    }
}

/// Parses the `N` out of a `+wasix.N` build-metadata suffix.
pub fn wasix_build_number(vers: &Version) -> Option<u64> {
    vers.build.as_str().strip_prefix("wasix.")?.parse().ok()
}

/// Every version published to this registry must carry a `+wasix.N` suffix.
pub fn validate_fork_version(vers: &Version) -> Result<()> {
    if wasix_build_number(vers).is_none() {
        bail!(
            "version `{vers}` must carry a `+wasix.N` build-metadata suffix \
             (e.g. `{}.{}.{}+wasix.1`)",
            vers.major,
            vers.minor,
            vers.patch
        );
    }
    Ok(())
}

/// Yank policy: for each upstream base version (major.minor.patch[-pre]),
/// only the highest `+wasix.N` build stays live; every other build is yanked.
/// Old builds remain fetchable through existing lockfiles.
///
/// The policy only ever *adds* yanks. A manually yanked latest build (e.g. a
/// broken release pulled with `cargo yank`) stays yanked when unrelated
/// versions are published; use the unyank endpoint to revive one.
pub fn apply_yank_policy(entries: &mut [IndexEntry]) {
    let mut latest: BTreeMap<(u64, u64, u64, String), u64> = BTreeMap::new();
    for entry in entries.iter() {
        let Some(build) = wasix_build_number(&entry.vers) else {
            continue;
        };
        let key = base_key(&entry.vers);
        let slot = latest.entry(key).or_insert(build);
        *slot = (*slot).max(build);
    }
    for entry in entries.iter_mut() {
        let Some(build) = wasix_build_number(&entry.vers) else {
            continue;
        };
        if latest[&base_key(&entry.vers)] != build {
            entry.yanked = true;
        }
    }
}

fn base_key(vers: &Version) -> (u64, u64, u64, String) {
    (vers.major, vers.minor, vers.patch, vers.pre.to_string())
}

pub fn parse_index_file(data: &[u8]) -> Result<Vec<IndexEntry>> {
    std::str::from_utf8(data)
        .context("index file is not UTF-8")?
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).context("parsing index entry"))
        .collect()
}

pub fn render_index_file(entries: &[IndexEntry]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for entry in entries {
        serde_json::to_writer(&mut out, entry)?;
        out.push(b'\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(vers: &str) -> IndexEntry {
        IndexEntry {
            name: "tokio".into(),
            vers: vers.parse().unwrap(),
            deps: vec![],
            cksum: "0".repeat(64),
            features: BTreeMap::new(),
            yanked: false,
            links: None,
            rust_version: None,
        }
    }

    #[test]
    fn index_paths() {
        assert_eq!(index_rel_path("a"), "1/a");
        assert_eq!(index_rel_path("ab"), "2/ab");
        assert_eq!(index_rel_path("abc"), "3/a/abc");
        assert_eq!(index_rel_path("tokio"), "to/ki/tokio");
        assert_eq!(index_rel_path("Inflector"), "in/fl/inflector");
    }

    #[test]
    fn index_path_shapes() {
        assert!(is_index_path("1/a"));
        assert!(is_index_path("2/ab"));
        assert!(is_index_path("3/a/abc"));
        assert!(is_index_path("to/ki/tokio"));
        assert!(is_index_path("so/ck/socket2"));
        assert!(!is_index_path("config.json"));
        assert!(!is_index_path("to/ki/"));
        assert!(!is_index_path("xx/yy/tokio"));
        assert!(!is_index_path("3/x/abc"));
        assert!(!is_index_path("a/b/c/d"));
        assert!(!is_index_path("to/ki/tok io"));
    }

    #[test]
    fn build_numbers() {
        assert_eq!(
            wasix_build_number(&"1.24.2+wasix.1".parse().unwrap()),
            Some(1)
        );
        assert_eq!(
            wasix_build_number(&"1.24.2+wasix.12".parse().unwrap()),
            Some(12)
        );
        assert_eq!(wasix_build_number(&"1.24.2".parse().unwrap()), None);
        assert_eq!(wasix_build_number(&"1.24.2+other.1".parse().unwrap()), None);
    }

    #[test]
    fn yank_policy_keeps_latest_build_per_base() {
        let mut entries = vec![
            entry("1.24.2+wasix.1"),
            entry("1.24.2+wasix.2"),
            entry("1.38.0+wasix.1"),
            entry("2.0.0-alpha.1+wasix.1"),
            entry("2.0.0-alpha.1+wasix.3"),
        ];
        apply_yank_policy(&mut entries);
        let yanked: Vec<bool> = entries.iter().map(|e| e.yanked).collect();
        assert_eq!(yanked, vec![true, false, false, true, false]);
    }

    #[test]
    fn yank_policy_never_unyanks() {
        let mut broken_latest = entry("1.38.0+wasix.2");
        broken_latest.yanked = true;
        let mut entries = vec![
            entry("1.38.0+wasix.1"),
            broken_latest,
            entry("1.24.2+wasix.1"),
        ];
        apply_yank_policy(&mut entries);
        // The manually yanked latest build of 1.38.0 stays yanked even though
        // the policy ran for an unrelated publish.
        assert!(entries[0].yanked);
        assert!(entries[1].yanked);
        assert!(!entries[2].yanked);
    }
}
