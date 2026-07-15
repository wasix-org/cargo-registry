mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use common::*;
use tower::ServiceExt;
use wasix_cargo_registry::auth::hash_token;
use wasix_cargo_registry::routes::{router, AppState};
use wasix_cargo_registry::storage::{LocalStorage, Storage};

const BASE: &str = "https://registry.example.com";

fn test_app() -> (Router, tempfile::TempDir) {
    init_tracing();
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::Local(LocalStorage::new(dir.path().to_owned()).unwrap());
    let state = Arc::new(AppState::new(
        storage,
        BASE.to_owned(),
        vec![hash_token(TOKEN)],
    ));
    (router(state), dir)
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

/// The publish index must show fork builds and nothing else: cargo's
/// pre-publish duplicate check ignores build metadata, so any live upstream
/// version leaking through (as the overlay root's passthrough does) would
/// block first-time fork publishes.
#[tokio::test]
async fn publish_index_serves_forks_and_404s_the_rest() {
    let (app, _dir) = test_app();

    // Same config.json as the overlay root, so publishes and yanks hit the
    // same API endpoints.
    let resp = get(&app, "/publish/config.json").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
    assert_eq!(json["dl"], format!("{BASE}/api/v1/crates"));
    assert_eq!(json["api"], BASE);

    // Unknown crates 404 instead of redirecting to crates.io.
    let resp = get(&app, "/publish/to/ki/tokio").await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Once a fork exists, its index file is served identically to the
    // overlay root's, ETag revalidation included.
    assert_eq!(
        publish(&app, "tokio", "1.24.2+wasix.1", TOKEN)
            .await
            .status(),
        StatusCode::OK
    );
    let resp = get(&app, "/publish/to/ki/tokio").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let etag = resp.headers().get(header::ETAG).unwrap().clone();
    let via_publish = body_bytes(resp).await;
    let via_overlay = body_bytes(get(&app, "/to/ki/tokio").await).await;
    assert_eq!(via_publish, via_overlay);
    let resp = app
        .clone()
        .oneshot(
            Request::get("/publish/to/ki/tokio")
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);

    // Junk paths under /publish/ are 404s too.
    let resp = get(&app, "/publish/not-an-index-path").await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn non_index_paths_are_not_redirected() {
    let (app, _dir) = test_app();
    for uri in [
        "/favicon.ico",
        "/a/b/c/d",
        "/xx/yy/tokio",
        "/index/to/ki/tokio",
    ] {
        let resp = get(&app, uri).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
    }
}

#[tokio::test]
async fn root_serves_landing_page() {
    let (app, _dir) = test_app();
    let resp = get(&app, "/").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    assert!(body.contains(&format!("sparse+{BASE}/")), "{body}");
}

fn cache_control(resp: &axum::response::Response) -> Option<&str> {
    resp.headers()
        .get(header::CACHE_CONTROL)
        .map(|v| v.to_str().unwrap())
}

/// CDN cache policy: immutable download responses are cacheable, everything
/// whose content can change on publish/yank must carry no cache headers
/// (Edge only caches responses with explicit Cache-Control).
#[tokio::test]
async fn cdn_cache_headers() {
    let (app, _dir) = test_app();
    assert_eq!(
        publish(&app, "tokio", "1.24.2+wasix.1", TOKEN)
            .await
            .status(),
        StatusCode::OK
    );

    // Immutable: fork download bytes and version-addressed passthrough 307s.
    let resp = get(&app, "/api/v1/crates/tokio/1.24.2+wasix.1/download").await;
    assert_eq!(cache_control(&resp), Some("public, max-age=31536000"));
    let resp = get(&app, "/api/v1/crates/serde/1.0.200/download").await;
    assert_eq!(cache_control(&resp), Some("public, max-age=31536000"));

    // Never cached: index files (rewritten by publish/yank), index
    // passthrough 307s (wrong once a fork exists), download 404s (valid
    // after a publish).
    let resp = get(&app, "/to/ki/tokio").await;
    assert_eq!(cache_control(&resp), None);
    let resp = get(&app, "/se/rd/serde").await;
    assert_eq!(cache_control(&resp), None);
    let resp = get(&app, "/api/v1/crates/tokio/9.9.9+wasix.1/download").await;
    assert_eq!(cache_control(&resp), None);
    // Publish-index responses change on publish/yank like the overlay's, and
    // its 404s become wrong on a crate's first publish.
    let resp = get(&app, "/publish/to/ki/tokio").await;
    assert_eq!(cache_control(&resp), None);
    let resp = get(&app, "/publish/se/rd/serde").await;
    assert_eq!(cache_control(&resp), None);

    // Briefly cacheable static pages.
    let resp = get(&app, "/").await;
    assert_eq!(cache_control(&resp), Some("public, max-age=300"));
    let resp = get(&app, "/config.json").await;
    assert_eq!(cache_control(&resp), Some("public, max-age=300"));
    let resp = get(&app, "/publish/config.json").await;
    assert_eq!(cache_control(&resp), Some("public, max-age=300"));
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
        publish(&app, "socket2", "0.4.9+wasix.1", TOKEN)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        publish(&app, "socket2", "0.4.9+wasix.2", TOKEN)
            .await
            .status(),
        StatusCode::OK
    );
    // A different upstream base version is unaffected by the yank policy.
    assert_eq!(
        publish(&app, "socket2", "0.5.5+wasix.1", TOKEN)
            .await
            .status(),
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
async fn etag_mismatch_returns_full_body() {
    let (app, _dir) = test_app();
    assert_eq!(
        publish(&app, "mycrate", "1.0.0+wasix.1", TOKEN)
            .await
            .status(),
        StatusCode::OK
    );
    let resp = app
        .clone()
        .oneshot(
            Request::get("/my/cr/mycrate")
                .header(header::IF_NONE_MATCH, "\"bogus\"")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(!body_bytes(resp).await.is_empty());
}

#[tokio::test]
async fn corrupt_index_file_fails_publish_cleanly() {
    let (app, dir) = test_app();
    let index_path = dir.path().join("index/ba/dc/badcrate");
    std::fs::create_dir_all(index_path.parent().unwrap()).unwrap();
    std::fs::write(&index_path, b"this is not json\n").unwrap();

    // Reads serve the file as-is (cargo surfaces the parse error), but
    // mutations must refuse to regenerate an index they can't parse.
    let resp = publish(&app, "badcrate", "1.0.0+wasix.1", TOKEN).await;
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    // The corrupt file was not overwritten.
    assert_eq!(std::fs::read(&index_path).unwrap(), b"this is not json\n");
}

#[tokio::test]
async fn concurrent_publishes_are_serialized() {
    let (app, _dir) = test_app();

    // Different versions of the same crate racing: all must land.
    let (r1, r2, r3) = tokio::join!(
        publish(&app, "tokio", "1.24.2+wasix.1", TOKEN),
        publish(&app, "tokio", "1.38.0+wasix.1", TOKEN),
        publish(&app, "tokio", "2.0.0+wasix.1", TOKEN),
    );
    for r in [&r1, &r2, &r3] {
        assert_eq!(r.status(), StatusCode::OK);
    }
    let resp = get(&app, "/to/ki/tokio").await;
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    assert_eq!(body.lines().count(), 3, "{body}");

    // The same version racing itself: exactly one wins.
    let (a, b) = tokio::join!(
        publish(&app, "dup", "1.0.0+wasix.1", TOKEN),
        publish(&app, "dup", "1.0.0+wasix.1", TOKEN),
    );
    let mut statuses = [a.status().as_u16(), b.status().as_u16()];
    statuses.sort();
    assert_eq!(statuses, [200, 400]);
    let resp = get(&app, "/3/d/dup").await;
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    assert_eq!(body.lines().count(), 1, "{body}");
}

/// A dead instance's leftover lock first makes mutations 503, then ages out
/// and is stolen, after which publishing works again.
#[tokio::test]
async fn publish_recovers_from_abandoned_lock() {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::Local(LocalStorage::new(dir.path().to_owned()).unwrap());
    let lock_cfg = wasix_cargo_registry::lock::LockConfig {
        ttl: std::time::Duration::from_millis(150),
        acquire_timeout: std::time::Duration::from_millis(50),
        poll_interval: std::time::Duration::from_millis(10),
    };
    let state = Arc::new(
        AppState::new(storage, BASE.to_owned(), vec![hash_token(TOKEN)]).with_lock_config(lock_cfg),
    );
    let app = router(state);

    // Plant a lock as if an instance died mid-mutation.
    std::fs::create_dir_all(dir.path().join("locks")).unwrap();
    std::fs::write(dir.path().join("locks/mycrate"), b"dead-instance-id").unwrap();

    // While the lock is fresh, mutations report busy.
    let resp = publish(&app, "mycrate", "1.0.0+wasix.1", TOKEN).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Once it ages past the TTL, the next mutation steals it and proceeds.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let resp = publish(&app, "mycrate", "1.0.0+wasix.1", TOKEN).await;
    assert_eq!(resp.status(), StatusCode::OK);
    // The lock is released afterwards.
    assert!(!dir.path().join("locks/mycrate").exists());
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

/// Spawns a mock upstream sparse index serving `body` for every request and
/// counting hits. Returns (base_url, hit_counter). Needs a real TCP
/// listener: WASIX test runs must pass networking through to wasmer
/// (`-W,--net` in CI).
async fn mock_upstream(body: &'static str) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use axum::routing::any;
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits2 = hits.clone();
    let app = Router::new().fallback(any(move || {
        let hits = hits2.clone();
        async move {
            hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            body
        }
    }));
    // An ephemeral `:0` bind would be nicer, but wasmer's virtual socket
    // layer reports `0.0.0.0:0` from local_addr, so use a fixed obscure port
    // that works on both the host and under WASIX.
    const MOCK_UPSTREAM_PORT: u16 = 49173;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", MOCK_UPSTREAM_PORT))
        .await
        .unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://127.0.0.1:{MOCK_UPSTREAM_PORT}"), hits)
}

const UPSTREAM_SOCKET2: &str = concat!(
    r#"{"name":"socket2","vers":"0.4.0","deps":[],"cksum":"aa","features":{},"yanked":false}"#,
    "\n",
    r#"{"name":"socket2","vers":"0.4.9","deps":[],"cksum":"bb","features":{},"yanked":false}"#,
    "\n",
    r#"{"name":"socket2","vers":"0.5.0","deps":[],"cksum":"cc","features":{},"yanked":false,"v":2}"#,
    "\n",
    r#"{"name":"socket2","vers":"0.5.1","deps":[],"cksum":"dd","features":{},"yanked":true}"#,
    "\n",
);

fn shadow_app(upstream_url: &str) -> (Router, tempfile::TempDir) {
    init_tracing();
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::Local(LocalStorage::new(dir.path().to_owned()).unwrap());
    let state = Arc::new(
        AppState::new(storage, BASE.to_owned(), vec![hash_token(TOKEN)])
            .with_upstream_index(upstream_url),
    );
    (router(state), dir)
}

async fn put_shadow_limit(
    app: &Router,
    name: &str,
    limit: &str,
    token: &str,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::put(format!("/api/v1/crates/{name}/shadow-limit"))
                .header(header::AUTHORIZATION, token)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(r#"{{"limit":"{limit}"}}"#)))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn shadow_limit_merges_upstream_above_limit() {
    let (upstream, hits) = mock_upstream(UPSTREAM_SOCKET2).await;
    let (app, _dir) = shadow_app(&upstream);
    // A fork build exists for 0.4.9, so the crate is shadowed.
    assert_eq!(
        publish(&app, "socket2", "0.4.9+wasix.1", TOKEN)
            .await
            .status(),
        StatusCode::OK
    );

    // Without a limit: fork builds only, upstream never contacted.
    let body = String::from_utf8(body_bytes(get(&app, "/so/ck/socket2").await).await).unwrap();
    assert_eq!(body.lines().count(), 1, "{body}");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Requires auth.
    let resp = put_shadow_limit(&app, "socket2", "0.4.9", "wrong-token").await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let resp = put_shadow_limit(&app, "socket2", "0.4.9", TOKEN).await;
    assert_eq!(resp.status(), StatusCode::OK);

    // Merged view: the fork build, upstream 0.5.0 (with its extra `v` field
    // intact) and yanked 0.5.1 — but not 0.4.0 (below the limit) and not
    // upstream 0.4.9 (at the limit, but its base collides with a fork
    // build, and the fork wins).
    let body = String::from_utf8(body_bytes(get(&app, "/so/ck/socket2").await).await).unwrap();
    assert!(body.contains("0.4.9+wasix.1"), "{body}");
    assert!(
        body.contains(r#""vers":"0.5.0""#) && body.contains(r#""v":2"#),
        "{body}"
    );
    assert!(body.contains(r#""vers":"0.5.1""#), "{body}");
    assert!(!body.contains(r#""vers":"0.4.0""#), "{body}");
    assert!(
        !body.contains(r#"{"name":"socket2","vers":"0.4.9","#),
        "{body}"
    );
    assert_eq!(body.lines().count(), 3, "{body}");

    // The publish index stays forks-only regardless of the limit.
    let body =
        String::from_utf8(body_bytes(get(&app, "/publish/so/ck/socket2").await).await).unwrap();
    assert_eq!(body.lines().count(), 1, "{body}");

    // Upstream data is cached: repeated overlay reads cost no new fetches.
    let _ = get(&app, "/so/ck/socket2").await;
    let _ = get(&app, "/so/ck/socket2").await;
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Listing shows the limit.
    let resp = get(&app, "/api/v1/shadow-limits").await;
    let json: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
    assert_eq!(json["socket2"], "0.4.9");

    // Clearing restores full shadowing immediately.
    let resp = app
        .clone()
        .oneshot(
            Request::delete("/api/v1/crates/socket2/shadow-limit")
                .header(header::AUTHORIZATION, TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(body_bytes(get(&app, "/so/ck/socket2").await).await).unwrap();
    assert_eq!(body.lines().count(), 1, "{body}");
}

#[tokio::test]
async fn shadow_limit_survives_upstream_outage_gracefully() {
    // Point at a dead upstream: merge degrades to fork-only entries.
    let (app, _dir) = shadow_app("http://127.0.0.1:1");
    assert_eq!(
        publish(&app, "socket2", "0.4.9+wasix.1", TOKEN)
            .await
            .status(),
        StatusCode::OK
    );
    let resp = put_shadow_limit(&app, "socket2", "0.4.9", TOKEN).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = get(&app, "/so/ck/socket2").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    assert_eq!(body.lines().count(), 1, "{body}");
}

#[tokio::test]
async fn shadow_limit_validation() {
    let (app, _dir) = test_app();
    // Build metadata in the limit is rejected.
    let resp = put_shadow_limit(&app, "socket2", "0.4.9+wasix.1", TOKEN).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    // Garbage bodies are rejected.
    let resp = app
        .clone()
        .oneshot(
            Request::put("/api/v1/crates/socket2/shadow-limit")
                .header(header::AUTHORIZATION, TOKEN)
                .body(Body::from("not json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn list_page_shows_crates_versions_and_limits() {
    let (app, _dir) = test_app();
    assert_eq!(
        publish(&app, "socket2", "0.4.9+wasix.1", TOKEN)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        publish(&app, "socket2", "0.5.5+wasix.1", TOKEN)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        publish(&app, "mio", "0.8.9+wasix.1", TOKEN).await.status(),
        StatusCode::OK
    );
    // Yank one build and set limits (one for a hosted crate, one without
    // fork builds).
    let resp = app
        .clone()
        .oneshot(
            Request::delete("/api/v1/crates/socket2/0.4.9+wasix.1/yank")
                .header(header::AUTHORIZATION, TOKEN)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        put_shadow_limit(&app, "socket2", "0.6.0", TOKEN)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        put_shadow_limit(&app, "ring", "0.17.0", TOKEN)
            .await
            .status(),
        StatusCode::OK
    );

    let resp = get(&app, "/list").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/html; charset=utf-8"
    );
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    // Crates sorted, versions indented, yank and limits annotated.
    let mio_at = body.find("\nmio\n").expect(&body);
    let socket2_at = body.find("\nsocket2 (shadow limit 0.6.0").expect(&body);
    assert!(mio_at < socket2_at, "{body}");
    assert!(body.contains("    0.4.9+wasix.1 (yanked)\n"), "{body}");
    assert!(body.contains("    0.5.5+wasix.1\n"), "{body}");
    assert!(body.contains("    0.8.9+wasix.1\n"), "{body}");
    assert!(
        body.contains("shadow limits without fork builds:\n    ring 0.17.0"),
        "{body}"
    );
    assert!(body.starts_with("<!doctype html>"), "{body}");
}

#[tokio::test]
async fn health_reflects_storage_state() {
    let (app, dir) = test_app();

    // Healthy: storage reachable (the limits document may simply not exist).
    let resp = get(&app, "/health").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(cache_control(&resp), None, "health must never be cacheable");
    let json: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
    assert_eq!(json["status"], "ok");

    // Break the storage read path: a directory where the limits document
    // lives makes the fixed-key read error out.
    std::fs::create_dir(dir.path().join("shadow-limits.json")).unwrap();
    let resp = get(&app, "/health").await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let json: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
    assert_eq!(json["status"], "unhealthy");
}
