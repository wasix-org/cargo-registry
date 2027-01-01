//! Integration test for the S3 storage backend, against a throwaway SeaweedFS
//! container. Skips (passing) when docker isn't available so the rest of the
//! suite stays runnable everywhere.

mod common;

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use bytes::Bytes;
use common::*;
use wasix_cargo_registry::auth::hash_token;
use wasix_cargo_registry::lock;
use wasix_cargo_registry::routes::{router, AppState};
use wasix_cargo_registry::storage::{CrateDelivery, Expected, PutOutcome, S3Storage, Storage};

/// Keep in sync with the image pulled in `.github/workflows/ci.yml`.
const IMAGE: &str = "chrislusf/seaweedfs:4.47";
const ACCESS_KEY: &str = "test-access-key";
const SECRET_KEY: &str = "test-secret-key";
const BUCKET: &str = "test-registry";

struct SeaweedFs {
    name: String,
    port: u16,
}

impl SeaweedFs {
    /// Starts a SeaweedFS container with a fresh bucket. Returns `None` when
    /// docker is unavailable or SeaweedFS can't be brought up.
    fn try_start() -> Option<Self> {
        let docker_ok = Command::new("docker")
            .arg("version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !docker_ok {
            return None;
        }

        let port = free_port();
        let seaweedfs = Self {
            name: format!("wasix-registry-test-seaweedfs-{port}"),
            port,
        };
        let started = Command::new("docker")
            .args([
                "run",
                "-d",
                "--rm",
                "--name",
                &seaweedfs.name,
                "-p",
                &format!("127.0.0.1:{port}:9000"),
                "-e",
                &format!("AWS_ACCESS_KEY_ID={ACCESS_KEY}"),
                "-e",
                &format!("AWS_SECRET_ACCESS_KEY={SECRET_KEY}"),
                IMAGE,
                "mini",
                "-dir=/data",
                "-ip.bind=0.0.0.0",
                "-s3.port=9000",
                "-master.telemetry=false",
                &format!("-bucket={BUCKET}"),
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !started {
            return None;
        }
        // The server creates the bucket after it starts to answer `/healthz`,
        // so the readiness probe is a signed request for the bucket.
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            let bucket_ok = Command::new("docker")
                .args([
                    "exec",
                    &seaweedfs.name,
                    "curl",
                    "-f",
                    "--aws-sigv4",
                    "aws:amz:us-east-1:s3",
                    "-u",
                    &format!("{ACCESS_KEY}:{SECRET_KEY}"),
                    &format!("http://127.0.0.1:9000/{BUCKET}"),
                ])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if bucket_ok {
                return Some(seaweedfs);
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        None
    }

    fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

impl Drop for SeaweedFs {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["stop", "-t", "1", &self.name])
            .output();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test]
async fn s3_backend_end_to_end() {
    let Some(seaweedfs) = SeaweedFs::try_start() else {
        eprintln!("SKIPPED s3_backend_end_to_end: docker/SeaweedFS unavailable");
        return;
    };

    let storage = Storage::S3(
        S3Storage::new(
            &seaweedfs.endpoint(),
            "us-east-1",
            BUCKET,
            ACCESS_KEY,
            SECRET_KEY,
        )
        .unwrap(),
    );

    // Storage primitives: missing key, round trip, overwrite.
    assert!(storage.get("index/to/ki/tokio").await.unwrap().is_none());
    storage
        .put("some/key", Bytes::from_static(b"hello"))
        .await
        .unwrap();
    assert_eq!(
        &storage.get("some/key").await.unwrap().unwrap()[..],
        b"hello"
    );
    storage
        .put("some/key", Bytes::from_static(b"world"))
        .await
        .unwrap();
    assert_eq!(
        &storage.get("some/key").await.unwrap().unwrap()[..],
        b"world"
    );

    // Listing: missing prefix → empty; prefix-scoped keys only.
    assert!(storage.list("index/").await.unwrap().is_empty());
    storage
        .put("index/to/ki/tokio", Bytes::from_static(b"{}"))
        .await
        .unwrap();
    storage
        .put("index/3/m/mio", Bytes::from_static(b"{}"))
        .await
        .unwrap();
    let mut keys = storage.list("index/").await.unwrap();
    keys.sort();
    assert_eq!(keys, ["index/3/m/mio", "index/to/ki/tokio"]);
    storage.delete("index/to/ki/tokio").await.unwrap();
    storage.delete("index/3/m/mio").await.unwrap();

    // Crate delivery: missing → None; present → presigned redirect whose URL
    // actually serves the bytes (also exercises `+` in the object key).
    let key = "crates/x/x-1.0.0+wasix.1.crate";
    assert!(storage.deliver_crate(key).await.unwrap().is_none());
    storage
        .put(key, Bytes::from_static(b"raw-tarball"))
        .await
        .unwrap();
    match storage.deliver_crate(key).await.unwrap().unwrap() {
        CrateDelivery::Redirect(url) => {
            assert!(url.contains("X-Amz-Signature"), "not presigned: {url}");
            let resp = reqwest::get(&url).await.unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::OK);
            assert_eq!(&resp.bytes().await.unwrap()[..], b"raw-tarball");
        }
        CrateDelivery::Bytes(_) => panic!("s3 backend should deliver via presigned redirect"),
    }

    // Conditional writes MUST be honored by the backend — the mutation lock
    // and index fencing depend on them. If the provider ignores If-None-Match
    // or If-Match, these assertions fail loudly.
    assert!(matches!(
        storage
            .put_versioned("cond/key", Bytes::from_static(b"first"), Expected::Absent)
            .await
            .unwrap(),
        PutOutcome::Done
    ));
    assert!(matches!(
        storage
            .put_versioned("cond/key", Bytes::from_static(b"second"), Expected::Absent)
            .await
            .unwrap(),
        PutOutcome::Conflict
    ));
    let (data, etag) = storage.get_versioned("cond/key").await.unwrap().unwrap();
    assert_eq!(&data[..], b"first");
    let etag = etag.expect("S3 responses carry an ETag");
    assert!(matches!(
        storage
            .put_versioned(
                "cond/key",
                Bytes::from_static(b"second"),
                Expected::Version(etag.clone())
            )
            .await
            .unwrap(),
        PutOutcome::Done
    ));
    // The old ETag no longer matches: fenced write conflicts.
    assert!(matches!(
        storage
            .put_versioned(
                "cond/key",
                Bytes::from_static(b"third"),
                Expected::Version(etag)
            )
            .await
            .unwrap(),
        PutOutcome::Conflict
    ));
    assert_eq!(
        &storage.get("cond/key").await.unwrap().unwrap()[..],
        b"second"
    );
    // Metadata + delete used by lock staleness/steal.
    assert!(storage.modified_age("cond/key").await.unwrap().is_some());
    assert!(storage
        .modified_age("cond/missing")
        .await
        .unwrap()
        .is_none());
    storage.delete("cond/key").await.unwrap();
    assert!(storage.get("cond/key").await.unwrap().is_none());

    // Mutation lock lifecycle on S3.
    let cfg = lock::LockConfig {
        ttl: Duration::from_secs(60),
        acquire_timeout: Duration::from_millis(300),
        poll_interval: Duration::from_millis(50),
    };
    let held = lock::acquire(&storage, "tokio", &cfg)
        .await
        .unwrap()
        .unwrap();
    assert!(lock::acquire(&storage, "tokio", &cfg)
        .await
        .unwrap()
        .is_none());
    held.release().await;
    let reacquired = lock::acquire(&storage, "tokio", &cfg)
        .await
        .unwrap()
        .unwrap();
    reacquired.release().await;

    // Full registry flow on the S3 backend: publish → index → download.
    let state = Arc::new(AppState::new(
        storage,
        "http://registry.test".to_owned(),
        vec![hash_token(TOKEN)],
    ));
    let app = router(state);

    let resp = publish(&app, "tokio", "1.24.2+wasix.1", TOKEN).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = get(&app, "/to/ki/tokio").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = String::from_utf8(body_bytes(resp).await).unwrap();
    assert!(body.contains("\"vers\":\"1.24.2+wasix.1\""), "{body}");

    let resp = get(&app, "/api/v1/crates/tokio/1.24.2+wasix.1/download").await;
    assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
    // Presigned redirects expire and must never be CDN-cached.
    assert_eq!(
        resp.headers()
            .get(axum::http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, max-age=0")
    );
    let fetched = reqwest::get(location(&resp)).await.unwrap();
    assert_eq!(fetched.status(), reqwest::StatusCode::OK);
    assert_eq!(
        fetched.bytes().await.unwrap().to_vec(),
        crate_tarball("tokio", "1.24.2+wasix.1"),
    );

    // Passthrough behavior is storage-independent but must survive the S3
    // wiring: unknown crates still redirect to crates.io.
    let resp = get(&app, "/se/rd/serde").await;
    assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(location(&resp), "https://index.crates.io/se/rd/serde");
}
