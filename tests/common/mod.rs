// Shared helpers for integration tests. Each test binary compiles this
// module separately, so not every helper is used by every binary.
#![allow(dead_code)]

use axum::body::Body;
use axum::http::{header, Request};
use axum::Router;
use http_body_util::BodyExt;
use tower::ServiceExt;

pub const TOKEN: &str = "test-token";

/// Surfaces the server's tracing output (e.g. the cause behind a 500) in
/// test failures. Safe to call repeatedly.
pub fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "error".into()),
        )
        .try_init();
}

pub async fn body_bytes(resp: axum::response::Response) -> Vec<u8> {
    resp.into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec()
}

pub fn publish_body(name: &str, vers: &str) -> Vec<u8> {
    let meta = serde_json::json!({
        "name": name,
        "vers": vers,
        "deps": [{
            "name": "libc",
            "version_req": "^0.2",
            "features": [],
            "optional": false,
            "default_features": true,
            "target": null,
            "kind": "normal",
            "registry": "https://github.com/rust-lang/crates.io-index",
        }],
        "features": {},
        "authors": [],
        "description": "test",
    });
    let json = serde_json::to_vec(&meta).unwrap();
    let tarball = crate_tarball(name, vers);
    let mut body = Vec::new();
    body.extend_from_slice(&(json.len() as u32).to_le_bytes());
    body.extend_from_slice(&json);
    body.extend_from_slice(&(tarball.len() as u32).to_le_bytes());
    body.extend_from_slice(&tarball);
    body
}

/// The fake tarball bytes `publish_body` uploads for a given crate/version.
pub fn crate_tarball(name: &str, vers: &str) -> Vec<u8> {
    format!("tarball-of-{name}-{vers}").into_bytes()
}

pub async fn publish(
    app: &Router,
    name: &str,
    vers: &str,
    token: &str,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::put("/api/v1/crates/new")
                .header(header::AUTHORIZATION, token)
                .body(Body::from(publish_body(name, vers)))
                .unwrap(),
        )
        .await
        .unwrap()
}

pub async fn get(app: &Router, uri: &str) -> axum::response::Response {
    app.clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

pub fn location(resp: &axum::response::Response) -> &str {
    resp.headers()
        .get(header::LOCATION)
        .expect("Location header")
        .to_str()
        .unwrap()
}
