use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::index::{valid_crate_name, validate_fork_version, IndexDep, IndexEntry};

/// The JSON metadata cargo sends in a `PUT /api/v1/crates/new` request.
/// Fields we don't need (description, authors, …) are ignored.
#[derive(Debug, Deserialize)]
pub struct PublishMetadata {
    pub name: String,
    pub vers: Version,
    pub deps: Vec<PublishDep>,
    #[serde(default)]
    pub features: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub links: Option<String>,
    #[serde(default)]
    pub rust_version: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PublishDep {
    pub name: String,
    pub version_req: String,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub optional: bool,
    #[serde(default = "default_true")]
    pub default_features: bool,
    #[serde(default)]
    pub target: Option<String>,
    pub kind: String,
    #[serde(default)]
    pub registry: Option<String>,
    #[serde(default)]
    pub explicit_name_in_toml: Option<String>,
}

fn default_true() -> bool {
    true
}

pub struct PublishRequest {
    pub metadata: PublishMetadata,
    pub crate_file: Bytes,
}

/// Parses cargo's publish wire format: a 4-byte little-endian JSON length,
/// the JSON metadata, a 4-byte little-endian tarball length, and the tarball.
pub fn parse_publish_body(body: &Bytes) -> Result<PublishRequest> {
    let (json, next) = read_frame(body, 0).context("reading metadata frame")?;
    let (crate_file, end) = read_frame(body, next).context("reading crate frame")?;
    if end != body.len() {
        bail!("trailing garbage after crate tarball");
    }
    let metadata: PublishMetadata =
        serde_json::from_slice(&json).context("parsing publish metadata JSON")?;
    if crate_file.is_empty() {
        bail!("crate tarball is empty");
    }
    Ok(PublishRequest {
        metadata,
        crate_file,
    })
}

fn read_frame(body: &Bytes, offset: usize) -> Result<(Bytes, usize)> {
    let Some(len_bytes) = body.get(offset..offset + 4) else {
        bail!("truncated frame header");
    };
    let len = u32::from_le_bytes(len_bytes.try_into().unwrap()) as usize;
    let start = offset + 4;
    let Some(_) = body.get(start..start + len) else {
        bail!("truncated frame body");
    };
    Ok((body.slice(start..start + len), start + len))
}

const CRATES_IO_URLS: &[&str] = &[
    "https://github.com/rust-lang/crates.io-index",
    "sparse+https://index.crates.io/",
];

/// Converts publish metadata into the sparse-index entry format.
///
/// The `registry` field of every dependency that points at crates.io or at
/// this registry itself is normalized to `null` (= "same registry as this
/// index"). That keeps the whole dependency graph resolving through the
/// overlay, so transitive dependencies of forks pick up forks too.
pub fn to_index_entry(
    meta: &PublishMetadata,
    crate_file: &[u8],
    own_index_urls: &[String],
) -> Result<IndexEntry> {
    if !valid_crate_name(&meta.name) {
        bail!("invalid crate name `{}`", meta.name);
    }
    validate_fork_version(&meta.vers)?;
    let deps = meta
        .deps
        .iter()
        .map(|d| {
            let (name, package) = match &d.explicit_name_in_toml {
                Some(rename) => (rename.clone(), Some(d.name.clone())),
                None => (d.name.clone(), None),
            };
            // Dependencies may be any crates.io name, so only the charset is
            // checked (crates.io allows leading digits, unlike our forks).
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!("invalid dependency name `{name}`");
            }
            let registry = d.registry.as_deref().filter(|r| {
                !CRATES_IO_URLS.contains(r)
                    && !own_index_urls
                        .iter()
                        .any(|own| r.trim_end_matches('/') == own.trim_end_matches('/'))
            });
            Ok(IndexDep {
                name,
                req: d.version_req.clone(),
                features: d.features.clone(),
                optional: d.optional,
                default_features: d.default_features,
                target: d.target.clone(),
                kind: d.kind.clone(),
                registry: registry.map(str::to_owned),
                package,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(IndexEntry {
        name: meta.name.clone(),
        vers: meta.vers.clone(),
        deps,
        cksum: hex::encode(Sha256::digest(crate_file)),
        features: meta.features.clone(),
        yanked: false,
        links: meta.links.clone(),
        rust_version: meta.rust_version.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(payload: &[&[u8]]) -> Bytes {
        let mut out = Vec::new();
        for part in payload {
            out.extend_from_slice(&(part.len() as u32).to_le_bytes());
            out.extend_from_slice(part);
        }
        out.into()
    }

    fn meta_json(name: &str, vers: &str) -> String {
        format!(
            r#"{{"name":"{name}","vers":"{vers}","deps":[
                {{"name":"mio","version_req":"^0.8","features":[],"optional":false,
                  "default_features":true,"target":null,"kind":"normal",
                  "registry":"https://github.com/rust-lang/crates.io-index"}},
                {{"name":"libc","version_req":"^0.2","features":[],"optional":false,
                  "default_features":true,"target":null,"kind":"normal",
                  "registry":"https://other.example.com/index",
                  "explicit_name_in_toml":"renamed-libc"}}
            ],"features":{{"default":["mio"]}}}}"#
        )
    }

    #[test]
    fn parses_publish_body_and_converts() {
        let json = meta_json("tokio", "1.24.2+wasix.1");
        let body = frame(&[json.as_bytes(), b"fake-tarball"]);
        let req = parse_publish_body(&body).unwrap();
        assert_eq!(req.metadata.name, "tokio");
        assert_eq!(&req.crate_file[..], b"fake-tarball");

        let own = vec!["sparse+https://registry.example.com/".to_string()];
        let entry = to_index_entry(&req.metadata, &req.crate_file, &own).unwrap();
        assert_eq!(entry.vers.to_string(), "1.24.2+wasix.1");
        // crates.io dep normalized to same-registry
        assert_eq!(entry.deps[0].registry, None);
        assert_eq!(entry.deps[0].package, None);
        // third-party registry preserved; rename mapped to name/package
        assert_eq!(
            entry.deps[1].registry.as_deref(),
            Some("https://other.example.com/index")
        );
        assert_eq!(entry.deps[1].name, "renamed-libc");
        assert_eq!(entry.deps[1].package.as_deref(), Some("libc"));
        assert_eq!(entry.cksum, hex::encode(Sha256::digest(b"fake-tarball")));
    }

    #[test]
    fn rejects_versions_without_wasix_suffix() {
        let json = meta_json("tokio", "1.24.2");
        let body = frame(&[json.as_bytes(), b"t"]);
        let req = parse_publish_body(&body).unwrap();
        let err = to_index_entry(&req.metadata, &req.crate_file, &[]).unwrap_err();
        assert!(err.to_string().contains("+wasix.N"), "{err}");
    }

    #[test]
    fn rejects_truncated_bodies() {
        assert!(parse_publish_body(&Bytes::from_static(b"\x05\x00\x00\x00ab")).is_err());
        let json = meta_json("tokio", "1.24.2+wasix.1");
        let mut body = frame(&[json.as_bytes(), b"tarball"]).to_vec();
        body.push(0xff);
        assert!(parse_publish_body(&body.into()).is_err());
    }
}
