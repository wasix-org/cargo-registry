use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{header, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Redirect, Response},
    routing::{delete, get, put},
    Json, Router,
};
use sha2::{Digest, Sha256};

use crate::auth::{token_matches, TokenHash};
use crate::index::{
    apply_yank_policy, index_rel_path, is_index_path, parse_index_file, render_index_file,
    IndexEntry,
};
use crate::lock::{self, LockConfig, MutationLock};
use crate::publish::{parse_publish_body, to_index_entry};
use crate::shadow::{self, ShadowCache};
use crate::storage::{CrateDelivery, Expected, ObjectVersion, PutOutcome, Storage};

pub const CRATES_IO_INDEX: &str = "https://index.crates.io";
pub const CRATES_IO_STATIC: &str = "https://static.crates.io/crates";

/// Crates bigger than this are rejected at publish time.
const MAX_PUBLISH_BYTES: usize = 64 * 1024 * 1024;

/// CDN cache policy (Edge only caches responses that carry explicit
/// Cache-Control headers, so omitting them means "never cached"):
///
/// - Crate downloads are immutable — a published name@version never changes
///   (republishing requires a new `+wasix.N`) and the passthrough redirect
///   target is version-addressed — so both cache for a year.
/// - Index files must NEVER carry cache headers: they are rewritten by every
///   publish/yank, and a crate's passthrough redirect becomes wrong the
///   moment its first fork is published.
/// - Download 404s carry no headers either: a publish makes them valid.
const CACHE_IMMUTABLE: &str = "public, max-age=31536000";
const CACHE_STATIC: &str = "public, max-age=300";

pub struct AppState {
    pub storage: Storage,
    /// External base URL of this registry, without a trailing slash.
    pub base_url: String,
    /// Hashes of tokens accepted for publishing. Empty = publishing disabled.
    pub auth_tokens: Vec<TokenHash>,
    /// Timing for the cross-process, crate-scoped mutation locks.
    pub lock_cfg: LockConfig,
    /// Base URL of the upstream (crates.io) sparse index, without a trailing
    /// slash. Used for passthrough redirects and shadow-limit merges.
    pub upstream_index: String,
    /// TTL caches for shadow limits and upstream index data.
    pub shadow: ShadowCache,
    /// Client for shadow-limit fetches from the upstream index.
    pub http: reqwest::Client,
}

impl AppState {
    pub fn new(storage: Storage, base_url: String, auth_tokens: Vec<TokenHash>) -> Self {
        Self {
            storage,
            base_url: base_url.trim_end_matches('/').to_owned(),
            auth_tokens,
            lock_cfg: LockConfig::default(),
            upstream_index: CRATES_IO_INDEX.to_owned(),
            shadow: ShadowCache::default(),
            http: reqwest::Client::new(),
        }
    }

    pub fn with_lock_config(mut self, lock_cfg: LockConfig) -> Self {
        self.lock_cfg = lock_cfg;
        self
    }

    pub fn with_upstream_index(mut self, url: &str) -> Self {
        self.upstream_index = url.trim_end_matches('/').to_owned();
        self
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(root))
        .route("/health", get(health))
        .route("/list", get(list_page))
        .route("/config.json", get(config_json))
        .route("/publish/config.json", get(config_json))
        .route("/publish/{*path}", get(publish_index))
        .route("/api/v1/crates/{name}/{version}/download", get(download))
        .route(
            "/api/v1/crates/new",
            put(publish).layer(DefaultBodyLimit::max(MAX_PUBLISH_BYTES)),
        )
        .route("/api/v1/crates/{name}/{version}/yank", delete(yank))
        .route("/api/v1/crates/{name}/{version}/unyank", put(unyank))
        .route(
            "/api/v1/crates/{name}/shadow-limit",
            put(set_shadow_limit).delete(clear_shadow_limit),
        )
        .route("/api/v1/shadow-limits", get(list_shadow_limits))
        .fallback(get(index_or_passthrough))
        .with_state(state)
}

/// Error body in the shape cargo expects: `{"errors":[{"detail":"..."}]}`.
fn registry_error(status: StatusCode, detail: impl Into<String>) -> Response {
    let body = serde_json::json!({ "errors": [{ "detail": detail.into() }] });
    (status, Json(body)).into_response()
}

/// Human-facing landing page; also what Edge's post-deploy health probe
/// hits, so it must return 200.
async fn root(State(state): State<Arc<AppState>>) -> Response {
    (
        [
            (header::CACHE_CONTROL, CACHE_STATIC),
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
        ],
        format!(
            "WASIX cargo registry\n\
             \n\
             Serves WASIX forks of public crates; everything else is\n\
             redirected to crates.io. Use it via source replacement in\n\
             .cargo/config.toml:\n\
             \n\
             [source.crates-io]\n\
             replace-with = \"wasix\"\n\
             \n\
             [source.wasix]\n\
             registry = \"sparse+{base}/\"\n\
             \n\
             Publishing goes through the forks-only index instead:\n\
             \n\
             CARGO_REGISTRIES_WASIX_INDEX=\"sparse+{base}/publish/\"\n\
             \n\
             https://github.com/wasix-org/cargo-registry\n",
            base = state.base_url
        ),
    )
        .into_response()
}

/// Health probe that actually exercises the storage backend: one bounded
/// read of a fixed, content-independent key (missing is healthy — an empty
/// registry works fine). Never carries cache headers: a CDN-served 200
/// would mask a dead backend. Upstream (crates.io) reachability is
/// deliberately not part of health — shadow-limit merges degrade gracefully
/// without it.
async fn health(State(state): State<Arc<AppState>>) -> Response {
    match state.storage.get(shadow::LIMITS_KEY).await {
        Ok(_) => Json(serde_json::json!({ "status": "ok", "storage": "ok" })).into_response(),
        Err(e) => {
            tracing::error!("health check storage read failed: {e:#}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "status": "unhealthy", "storage": "error" })),
            )
                .into_response()
        }
    }
}

/// Human-facing inventory: every hosted crate with its fork builds and
/// shadow limit, as a plain `<pre>` page.
async fn list_page(State(state): State<Arc<AppState>>) -> Response {
    let keys = match state.storage.list("index/").await {
        Ok(keys) => keys,
        Err(e) => {
            tracing::error!("listing index files: {e:#}");
            return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
        }
    };
    let mut limits = match shadow::load_limits(&state.storage).await {
        Ok(limits) => limits,
        Err(e) => {
            tracing::error!("reading {}: {e:#}", shadow::LIMITS_KEY);
            return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
        }
    };

    let mut crates: Vec<&str> = keys.iter().filter_map(|k| k.rsplit('/').next()).collect();
    crates.sort_unstable();

    let mut out = String::from("WASIX cargo registry — hosted fork builds\n");
    for name in crates {
        out.push('\n');
        out.push_str(name);
        match limits.remove(name) {
            Some(limit) => out.push_str(&format!(
                " (shadow limit {limit}: upstream serves {limit} and above)\n"
            )),
            None => out.push('\n'),
        }
        let entries = match state
            .storage
            .get(&format!("index/{}", index_rel_path(name)))
            .await
        {
            Ok(Some(data)) => parse_index_file(&data).unwrap_or_default(),
            _ => Vec::new(),
        };
        for entry in entries {
            out.push_str("    ");
            out.push_str(&entry.vers.to_string());
            if entry.yanked {
                out.push_str(" (yanked)");
            }
            out.push('\n');
        }
    }
    if !limits.is_empty() {
        out.push_str("\nshadow limits without fork builds:\n");
        let mut rest: Vec<_> = limits.into_iter().collect();
        rest.sort_unstable();
        for (name, limit) in rest {
            out.push_str(&format!("    {name} {limit}\n"));
        }
    }

    // Crate names and versions are charset-restricted, so `out` cannot
    // contain markup; no escaping needed inside the <pre>.
    (
        [
            (header::CACHE_CONTROL, CACHE_STATIC),
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        ],
        format!("<!doctype html><title>WASIX cargo registry</title><pre>{out}</pre>"),
    )
        .into_response()
}

async fn config_json(State(state): State<Arc<AppState>>) -> Response {
    (
        [(header::CACHE_CONTROL, CACHE_STATIC)],
        Json(serde_json::json!({
            "dl": format!("{}/api/v1/crates", state.base_url),
            "api": state.base_url,
        })),
    )
        .into_response()
}

/// What an index root answers for crates without local fork builds.
enum IndexMiss {
    /// Overlay root (`/`): redirect to the crates.io sparse index.
    Passthrough,
    /// Publish root (`/publish/`): plain 404. Publishers point cargo here so
    /// its pre-publish duplicate check — which ignores build metadata and
    /// would otherwise see live upstream crates.io versions through the
    /// passthrough — only ever sees fork builds.
    NotFound,
}

/// Serves index files for crates we host; everything else is redirected to
/// the crates.io sparse index. The registry itself never talks to crates.io.
async fn index_or_passthrough(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let path = uri.path().trim_start_matches('/').to_lowercase();
    serve_index(&state, &path, &headers, IndexMiss::Passthrough).await
}

/// The forks-only index for publishers; see [`IndexMiss::NotFound`].
async fn publish_index(
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
    headers: HeaderMap,
) -> Response {
    serve_index(&state, &path.to_lowercase(), &headers, IndexMiss::NotFound).await
}

async fn serve_index(
    state: &AppState,
    path: &str,
    headers: &HeaderMap,
    on_miss: IndexMiss,
) -> Response {
    if !is_index_path(path) {
        return registry_error(StatusCode::NOT_FOUND, "not found");
    }
    match state.storage.get(&format!("index/{path}")).await {
        Ok(Some(data)) => {
            // A shadow limit merges upstream versions above it into the
            // overlay's view; the publish index stays forks-only so cargo's
            // pre-publish duplicate check keeps seeing exactly the forks.
            let data = match on_miss {
                IndexMiss::Passthrough => shadow_merge(state, path, data).await,
                IndexMiss::NotFound => data,
            };
            let etag = format!("\"{}\"", hex::encode(Sha256::digest(&data)));
            if headers
                .get(header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|inm| inm == etag)
            {
                return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
            }
            ([(header::ETAG, etag)], data).into_response()
        }
        Ok(None) => match on_miss {
            IndexMiss::Passthrough => {
                Redirect::temporary(&format!("{}/{path}", state.upstream_index)).into_response()
            }
            IndexMiss::NotFound => registry_error(
                StatusCode::NOT_FOUND,
                "no WASIX fork builds published for this crate",
            ),
        },
        Err(e) => {
            tracing::error!("storage error reading index {path}: {e:#}");
            registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error")
        }
    }
}

/// Applies a shadow limit to a locally-served index file: fork builds stay
/// authoritative up to the limit, upstream versions above it are merged in
/// (fetched at most once per TTL per crate; see [`crate::shadow`]). Without
/// a limit — or when upstream is unreachable and nothing is cached — the
/// local file is served unchanged.
async fn shadow_merge(state: &AppState, path: &str, data: Bytes) -> Bytes {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some(limit) = state.shadow.limit_for(&state.storage, name).await else {
        return data;
    };
    let Some(upstream) = state
        .shadow
        .upstream_entries(&state.http, &state.upstream_index, name, path)
        .await
    else {
        return data;
    };
    shadow::merge_index(&data, &limit, &upstream).into()
}

#[derive(serde::Deserialize)]
struct ShadowLimitBody {
    limit: semver::Version,
}

/// `PUT /api/v1/crates/{name}/shadow-limit` — sets the version below which
/// fork builds shadow upstream; upstream releases at or above it show
/// through.
async fn set_shadow_limit(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Ok(body) = serde_json::from_slice::<ShadowLimitBody>(&body) else {
        return registry_error(
            StatusCode::BAD_REQUEST,
            r#"expected a JSON body like {"limit": "0.17.7"}"#,
        );
    };
    if let Err(e) = shadow::validate_limit(&body.limit) {
        return registry_error(StatusCode::BAD_REQUEST, format!("{e:#}"));
    }
    mutate_shadow_limits(&state, &name, &headers, Some(body.limit)).await
}

/// `DELETE /api/v1/crates/{name}/shadow-limit` — back to full shadowing.
async fn clear_shadow_limit(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    mutate_shadow_limits(&state, &name, &headers, None).await
}

async fn mutate_shadow_limits(
    state: &AppState,
    name: &str,
    headers: &HeaderMap,
    limit: Option<semver::Version>,
) -> Response {
    if let Some(resp) = check_auth(state, headers) {
        return resp;
    }
    let name = name.to_lowercase();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return registry_error(
            StatusCode::BAD_REQUEST,
            format!("invalid crate name `{name}`"),
        );
    }

    // The lock name contains a `.` so it can never collide with a crate's
    // mutation lock (crate names cannot contain dots).
    let lock = match lock::acquire(&state.storage, shadow::LIMITS_KEY, &state.lock_cfg).await {
        Ok(Some(lock)) => lock,
        Ok(None) => return mutation_busy(shadow::LIMITS_KEY),
        Err(e) => {
            tracing::error!("acquiring shadow-limits lock: {e:#}");
            return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
        }
    };
    let resp = async {
        let mut limits = match shadow::load_limits(&state.storage).await {
            Ok(limits) => limits,
            Err(e) => {
                tracing::error!("reading {}: {e:#}", shadow::LIMITS_KEY);
                return registry_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "corrupt limits document",
                );
            }
        };
        let changed = match &limit {
            Some(l) => limits.insert(name.clone(), l.clone()) != Some(l.clone()),
            None => limits.remove(&name).is_some(),
        };
        if changed {
            let rendered = match serde_json::to_vec_pretty(&limits) {
                Ok(r) => r,
                Err(e) => {
                    tracing::error!("rendering shadow limits: {e:#}");
                    return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
                }
            };
            if !lock.still_held().await {
                return mutation_busy(shadow::LIMITS_KEY);
            }
            if let Err(e) = state.storage.put(shadow::LIMITS_KEY, rendered.into()).await {
                tracing::error!("writing {}: {e:#}", shadow::LIMITS_KEY);
                return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
            }
        }
        state.shadow.invalidate_limits();
        match limit {
            Some(l) => tracing::info!("shadow limit for {name} set to {l}"),
            None => tracing::info!("shadow limit for {name} cleared"),
        }
        Json(serde_json::json!({ "ok": true })).into_response()
    }
    .await;
    lock.release().await;
    resp
}

/// `GET /api/v1/shadow-limits` — all configured limits, freshly read.
async fn list_shadow_limits(State(state): State<Arc<AppState>>) -> Response {
    match shadow::load_limits(&state.storage).await {
        Ok(limits) => Json(limits).into_response(),
        Err(e) => {
            tracing::error!("reading {}: {e:#}", shadow::LIMITS_KEY);
            registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error")
        }
    }
}

/// Storage key for a crate tarball.
fn crate_key(name: &str, version: &str) -> String {
    let lower = name.to_lowercase();
    format!("crates/{lower}/{lower}-{version}.crate")
}

async fn download(
    State(state): State<Arc<AppState>>,
    Path((name, version)): Path<(String, String)>,
) -> Response {
    // Fork versions always carry the +wasix suffix, so the version string
    // alone tells us whether the tarball lives here or on crates.io.
    if !version.contains("+wasix") {
        return (
            [(header::CACHE_CONTROL, CACHE_IMMUTABLE)],
            Redirect::temporary(&format!("{CRATES_IO_STATIC}/{name}/{name}-{version}.crate")),
        )
            .into_response();
    }
    match state
        .storage
        .deliver_crate(&crate_key(&name, &version))
        .await
    {
        Ok(Some(CrateDelivery::Bytes(data))) => (
            [
                (header::CACHE_CONTROL, CACHE_IMMUTABLE),
                (header::CONTENT_TYPE, "application/octet-stream"),
            ],
            data,
        )
            .into_response(),
        Ok(Some(CrateDelivery::Redirect(url))) => (
            // Presigned URLs expire; never let a CDN serve one past its TTL.
            [(header::CACHE_CONTROL, "private, max-age=0")],
            Redirect::temporary(&url),
        )
            .into_response(),
        Ok(None) => registry_error(
            StatusCode::NOT_FOUND,
            format!("crate `{name}@{version}` not found in the WASIX registry"),
        ),
        Err(e) => {
            tracing::error!("storage error delivering {name}@{version}: {e:#}");
            registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error")
        }
    }
}

async fn yank(
    State(state): State<Arc<AppState>>,
    Path((name, version)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    set_yanked(&state, &name, &version, &headers, true).await
}

async fn unyank(
    State(state): State<Arc<AppState>>,
    Path((name, version)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    set_yanked(&state, &name, &version, &headers, false).await
}

async fn set_yanked(
    state: &AppState,
    name: &str,
    version: &str,
    headers: &HeaderMap,
    yanked: bool,
) -> Response {
    if let Some(resp) = check_auth(state, headers) {
        return resp;
    }
    let vers: semver::Version = match version.parse() {
        Ok(v) => v,
        Err(e) => return registry_error(StatusCode::BAD_REQUEST, format!("invalid version: {e}")),
    };

    let lock = match lock::acquire(&state.storage, name, &state.lock_cfg).await {
        Ok(Some(lock)) => lock,
        Ok(None) => return mutation_busy(name),
        Err(e) => {
            tracing::error!("acquiring mutation lock for {name}: {e:#}");
            return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
        }
    };
    let resp = do_set_yanked(state, name, &vers, yanked, &lock).await;
    lock.release().await;
    resp
}

async fn do_set_yanked(
    state: &AppState,
    name: &str,
    vers: &semver::Version,
    yanked: bool,
    lock: &MutationLock<'_>,
) -> Response {
    let index_key = format!("index/{}", index_rel_path(name));
    let (mut entries, index_version) = match read_index(&state.storage, &index_key).await {
        Ok(Some((entries, version))) => (entries, version),
        Ok(None) => {
            return registry_error(
                StatusCode::NOT_FOUND,
                format!("crate `{name}` not found in the WASIX registry"),
            )
        }
        Err(resp) => return resp,
    };

    let Some(entry) = entries.iter_mut().find(|e| e.vers == *vers) else {
        return registry_error(
            StatusCode::NOT_FOUND,
            format!("version `{vers}` of `{name}` not found"),
        );
    };
    entry.yanked = yanked;

    let rendered = match render_index_file(&entries) {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("rendering index for {name}: {e:#}");
            return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };

    if !lock.still_held().await {
        return mutation_busy(name);
    }
    // The index existed (we read it), so `Version` fences on S3 and `Any`
    // falls back to the lock on the local backend.
    let expected = match index_version {
        Some(version) => Expected::Version(version),
        None => Expected::Any,
    };
    match state
        .storage
        .put_versioned(&index_key, rendered.into(), expected)
        .await
    {
        Ok(PutOutcome::Done) => {}
        Ok(PutOutcome::Conflict) => {
            tracing::warn!("index {index_key} changed under a fenced write; aborting yank");
            return mutation_busy(name);
        }
        Err(e) => {
            tracing::error!("storage error writing {index_key}: {e:#}");
            return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
        }
    }

    tracing::info!(
        "{} {name}@{vers}",
        if yanked { "yanked" } else { "unyanked" }
    );
    Json(serde_json::json!({ "ok": true })).into_response()
}

/// Returns an error response if the request isn't authorized to mutate the
/// registry, `None` if it is.
fn check_auth(state: &AppState, headers: &HeaderMap) -> Option<Response> {
    if state.auth_tokens.is_empty() {
        return Some(registry_error(
            StatusCode::FORBIDDEN,
            "mutations are disabled on this registry (no auth tokens configured)",
        ));
    }
    let authorized = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| token_matches(t, &state.auth_tokens));
    if !authorized {
        return Some(registry_error(
            StatusCode::FORBIDDEN,
            "invalid or missing auth token",
        ));
    }
    None
}

async fn publish(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Response {
    if let Some(resp) = check_auth(&state, &headers) {
        return resp;
    }

    let request = match parse_publish_body(&body) {
        Ok(r) => r,
        Err(e) => return registry_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };
    let own_urls = vec![
        state.base_url.clone(),
        format!("sparse+{}", state.base_url),
        format!("{}/publish", state.base_url),
        format!("sparse+{}/publish", state.base_url),
    ];
    let entry = match to_index_entry(&request.metadata, &request.crate_file, &own_urls) {
        Ok(e) => e,
        Err(e) => return registry_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };

    let lock = match lock::acquire(&state.storage, &entry.name, &state.lock_cfg).await {
        Ok(Some(lock)) => lock,
        Ok(None) => return mutation_busy(&entry.name),
        Err(e) => {
            tracing::error!("acquiring mutation lock for {}: {e:#}", entry.name);
            return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
        }
    };
    let resp = do_publish(&state, entry, request.crate_file, &lock).await;
    lock.release().await;
    resp
}

fn mutation_busy(name: &str) -> Response {
    registry_error(
        StatusCode::SERVICE_UNAVAILABLE,
        format!("another mutation of `{name}` is in progress; retry shortly"),
    )
}

/// Reads a crate's index file along with its version for fenced writes.
/// `Ok(None)` means the crate has no index file yet.
#[allow(clippy::result_large_err)] // the error is the response to send
async fn read_index(
    storage: &Storage,
    index_key: &str,
) -> Result<Option<(Vec<IndexEntry>, Option<ObjectVersion>)>, Response> {
    match storage.get_versioned(index_key).await {
        Ok(Some((data, version))) => match parse_index_file(&data) {
            Ok(entries) => Ok(Some((entries, version))),
            Err(e) => {
                tracing::error!("corrupt index file {index_key}: {e:#}");
                Err(registry_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "corrupt index file",
                ))
            }
        },
        Ok(None) => Ok(None),
        Err(e) => {
            tracing::error!("storage error reading {index_key}: {e:#}");
            Err(registry_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "storage error",
            ))
        }
    }
}

async fn do_publish(
    state: &AppState,
    entry: IndexEntry,
    crate_file: Bytes,
    lock: &MutationLock<'_>,
) -> Response {
    let index_key = format!("index/{}", index_rel_path(&entry.name));
    // The fence for the index write: `Absent` when the file doesn't exist
    // yet, ETag `Version` on S3, and `Any` (lock-guarded) on the local
    // backend, which has no version tokens.
    let (mut entries, expected) = match read_index(&state.storage, &index_key).await {
        Ok(Some((entries, Some(version)))) => (entries, Expected::Version(version)),
        Ok(Some((entries, None))) => (entries, Expected::Any),
        Ok(None) => (Vec::new(), Expected::Absent),
        Err(resp) => return resp,
    };

    if entries.iter().any(|e| e.vers == entry.vers) {
        return registry_error(
            StatusCode::BAD_REQUEST,
            format!(
                "version `{}` is already published; bump the `+wasix.N` build number",
                entry.vers
            ),
        );
    }

    let name = entry.name.clone();
    let vers = entry.vers.clone();
    entries.push(entry);
    apply_yank_policy(&mut entries);

    let rendered = match render_index_file(&entries) {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("rendering index for {name}: {e:#}");
            return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };

    // Fence: if we stalled long enough for the lock to be stolen, abort
    // before touching storage rather than clobber the thief's writes.
    if !lock.still_held().await {
        return mutation_busy(&name);
    }

    // Crate file first: an index entry pointing at a missing tarball would
    // break consumers, the reverse is merely unreferenced data.
    let key = crate_key(&name, &vers.to_string());
    let crate_written = state
        .storage
        .put_versioned(&key, crate_file.clone(), Expected::Absent)
        .await;
    match crate_written {
        Ok(PutOutcome::Done) => {}
        Ok(PutOutcome::Conflict) => {
            // A tarball exists for a version that's not in the index: an
            // earlier publish died between its two writes. We hold the lock
            // and verified the index, so replace the orphan.
            tracing::warn!("replacing orphaned crate file {key}");
            if let Err(e) = state.storage.put(&key, crate_file).await {
                tracing::error!("storage error writing {key}: {e:#}");
                return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
            }
        }
        Err(e) => {
            tracing::error!("storage error writing {key}: {e:#}");
            return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
        }
    }

    // On S3 the index write is additionally ETag-fenced, fully closing the
    // stale-lock race there; the local backend relies on the lock.
    match state
        .storage
        .put_versioned(&index_key, rendered.into(), expected)
        .await
    {
        Ok(PutOutcome::Done) => {}
        Ok(PutOutcome::Conflict) => {
            tracing::warn!("index {index_key} changed under a fenced write; aborting publish");
            return mutation_busy(&name);
        }
        Err(e) => {
            tracing::error!("storage error writing {index_key}: {e:#}");
            return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
        }
    }

    tracing::info!("published {name}@{vers}");
    Json(serde_json::json!({
        "warnings": { "invalid_categories": [], "invalid_badges": [], "other": [] }
    }))
    .into_response()
}
