use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use tower::ServiceExt;
use wasix_cargo_registry::auth::hash_token;
use wasix_cargo_registry::routes::{router, AppState};
use wasix_cargo_registry::storage::{LocalStorage, Storage};

const TOKEN: &str = "test-token";
const BASE: &str = "https://registry.wasix.org";

fn test_app() -> (Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::Local(LocalStorage::new(dir.path().to_owned()).unwrap());
    let state = Arc::new(AppState::new(
        storage,
        BASE.to_owned(),
        vec![hash_token(TOKEN)],
    ));
    (router(state), dir)
}

async fn body_bytes(resp: axum::response::Response) -> Vec<u8> {
    resp.into_body().collect().await.unwrap().to_bytes().to_vec()
}

fn publish_body(name: &str, vers: &str) -> Vec<u8> {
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
    let tarball = format!("tarball-of-{name}-{vers}").into_bytes();
    let mut body = Vec::new();
    body.extend_from_slice(&(json.len() as u32).to_le_bytes());
    body.extend_from_slice(&json);
    body.extend_from_slice(&(tarball.len() as u32).to_le_bytes());
    body.extend_from_slice(&tarball);
    body
}

async fn publish(app: &Router, name: &str, vers: &str, token: &str) -> axum::response::Response {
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

async fn get(app: &Router, uri: &str) -> axum::response::Response {
    app.clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

fn location(resp: &axum::response::Response) -> &str {
    resp.headers()
        .get(header::LOCATION)
        .expect("Location header")
        .to_str()
        .unwrap()
}

#[tokio::test]
async fn config_json_points_at_this_registry() {
    let (app, _dir) = test_app();
    let resp = get(&app, "/config.json").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
    assert_eq!(json["dl"], format!("{BASE}/api/v1/crates"));
    assert_eq!(json["api"], BASE);
}

#[tokio::test]
async fn unknown_crates_redirect_to_crates_io_index() {
    let (app, _dir) = test_app();
    let resp = get(&app, "/to/ki/tokio").await;
    assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(location(&resp), "https://index.crates.io/to/ki/tokio");

    // short-name layouts
    for (uri, expected) in [
        ("/1/a", "https://index.crates.io/1/a"),
        ("/2/ab", "https://index.crates.io/2/ab"),
        ("/3/a/abc", "https://index.crates.io/3/a/abc"),
    ] {
        let resp = get(&app, uri).await;
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT, "{uri}");
        assert_eq!(location(&resp), expected);
    }
}

#[tokio::test]
async fn non_index_paths_are_not_redirected() {
    let (app, _dir) = test_app();
    for uri in ["/", "/favicon.ico", "/a/b/c/d", "/xx/yy/tokio", "/index/to/ki/tokio"] {
        let resp = get(&app, uri).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
    }
}

#[tokio::test]
async fn publish_requires_valid_token() {
    let (app, _dir) = test_app();
    let resp = publish(&app, "mycrate", "1.0.0+wasix.1", "wrong-token").await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let resp = app
        .clone()
        .oneshot(
            Request::put("/api/v1/crates/new")
                .body(Body::from(publish_body("mycrate", "1.0.0+wasix.1")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn publish_rejects_versions_without_wasix_suffix() {
    let (app, _dir) = test_app();
    let resp = publish(&app, "mycrate", "1.0.0", TOKEN).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    assert!(body.contains("+wasix.N"), "{body}");
}

#[tokio::test]
async fn publish_then_serve_index_and_download() {
    let (app, _dir) = test_app();
    let resp = publish(&app, "tokio", "1.24.2+wasix.1", TOKEN).await;
    assert_eq!(resp.status(), StatusCode::OK);

    // Index file is served locally now, not redirected.
    let resp = get(&app, "/to/ki/tokio").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let etag = resp.headers().get(header::ETAG).unwrap().clone();
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    let entry: serde_json::Value = serde_json::from_str(body.lines().next().unwrap()).unwrap();
    assert_eq!(entry["name"], "tokio");
    assert_eq!(entry["vers"], "1.24.2+wasix.1");
    assert_eq!(entry["yanked"], false);
    // crates.io dep registry normalized to null (same registry = the overlay)
    assert_eq!(entry["deps"][0]["name"], "libc");
    assert!(entry["deps"][0].get("registry").is_none() || entry["deps"][0]["registry"].is_null());

    // ETag revalidation
    let resp = app
        .clone()
        .oneshot(
            Request::get("/to/ki/tokio")
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);

    // Download with a literal `+` (as cargo sends it).
    let resp = get(&app, "/api/v1/crates/tokio/1.24.2+wasix.1/download").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_bytes(resp).await, b"tarball-of-tokio-1.24.2+wasix.1");

    // Download with a percent-encoded `+`.
    let resp = get(&app, "/api/v1/crates/tokio/1.24.2%2Bwasix.1/download").await;
    assert_eq!(resp.status(), StatusCode::OK);

    // Unknown fork version 404s instead of redirecting.
    let resp = get(&app, "/api/v1/crates/tokio/9.9.9+wasix.1/download").await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn non_fork_downloads_redirect_to_crates_io() {
    let (app, _dir) = test_app();
    let resp = get(&app, "/api/v1/crates/serde/1.0.200/download").await;
    assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        location(&resp),
        "https://static.crates.io/crates/serde/serde-1.0.200.crate"
    );
}

#[tokio::test]
async fn republish_yanks_older_build_and_rejects_duplicates() {
    let (app, _dir) = test_app();
    assert_eq!(
        publish(&app, "socket2", "0.4.9+wasix.1", TOKEN).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        publish(&app, "socket2", "0.4.9+wasix.2", TOKEN).await.status(),
        StatusCode::OK
    );
    // A different upstream base version is unaffected by the yank policy.
    assert_eq!(
        publish(&app, "socket2", "0.5.5+wasix.1", TOKEN).await.status(),
        StatusCode::OK
    );

    let resp = get(&app, "/so/ck/socket2").await;
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    let entries: Vec<serde_json::Value> = body
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let yanked: Vec<(String, bool)> = entries
        .iter()
        .map(|e| {
            (
                e["vers"].as_str().unwrap().to_owned(),
                e["yanked"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        yanked,
        vec![
            ("0.4.9+wasix.1".to_owned(), true),
            ("0.4.9+wasix.2".to_owned(), false),
            ("0.5.5+wasix.1".to_owned(), false),
        ]
    );

    // Old (yanked) builds stay downloadable for existing lockfiles.
    let resp = get(&app, "/api/v1/crates/socket2/0.4.9+wasix.1/download").await;
    assert_eq!(resp.status(), StatusCode::OK);

    // Exact duplicate is rejected.
    let resp = publish(&app, "socket2", "0.4.9+wasix.2", TOKEN).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    assert!(body.contains("already published"), "{body}");
}

#[tokio::test]
async fn yank_and_unyank() {
    let (app, _dir) = test_app();
    assert_eq!(
        publish(&app, "mio", "0.8.11+wasix.1", TOKEN).await.status(),
        StatusCode::OK
    );

    let yank_uri = "/api/v1/crates/mio/0.8.11+wasix.1/yank";
    // Requires auth.
    let resp = app
        .clone()
        .oneshot(Request::delete(yank_uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let resp = app
        .clone()
        .oneshot(
            Request::delete(yank_uri)
                .header(header::AUTHORIZATION, TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = get(&app, "/3/m/mio").await;
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    assert!(body.contains("\"yanked\":true"), "{body}");

    // Unyank restores it.
    let resp = app
        .clone()
        .oneshot(
            Request::put("/api/v1/crates/mio/0.8.11+wasix.1/unyank")
                .header(header::AUTHORIZATION, TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = get(&app, "/3/m/mio").await;
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    assert!(body.contains("\"yanked\":false"), "{body}");

    // Yanking an unknown version 404s.
    let resp = app
        .clone()
        .oneshot(
            Request::delete("/api/v1/crates/mio/9.9.9+wasix.1/yank")
                .header(header::AUTHORIZATION, TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}
