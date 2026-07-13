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
};
use crate::publish::{parse_publish_body, to_index_entry};
use crate::storage::{CrateDelivery, Storage};

pub const CRATES_IO_INDEX: &str = "https://index.crates.io";
pub const CRATES_IO_STATIC: &str = "https://static.crates.io/crates";

/// Crates bigger than this are rejected at publish time.
const MAX_PUBLISH_BYTES: usize = 64 * 1024 * 1024;

pub struct AppState {
    pub storage: Storage,
    /// External base URL of this registry, without a trailing slash.
    pub base_url: String,
    /// Hashes of tokens accepted for publishing. Empty = publishing disabled.
    pub auth_tokens: Vec<TokenHash>,
    /// Serializes publishes so concurrent index rewrites can't race.
    publish_lock: tokio::sync::Mutex<()>,
}

impl AppState {
    pub fn new(storage: Storage, base_url: String, auth_tokens: Vec<TokenHash>) -> Self {
        Self {
            storage,
            base_url: base_url.trim_end_matches('/').to_owned(),
            auth_tokens,
            publish_lock: tokio::sync::Mutex::new(()),
        }
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/config.json", get(config_json))
        .route("/api/v1/crates/{name}/{version}/download", get(download))
        .route(
            "/api/v1/crates/new",
            put(publish).layer(DefaultBodyLimit::max(MAX_PUBLISH_BYTES)),
        )
        .route("/api/v1/crates/{name}/{version}/yank", delete(yank))
        .route("/api/v1/crates/{name}/{version}/unyank", put(unyank))
        .fallback(get(index_or_passthrough))
        .with_state(state)
}

/// Error body in the shape cargo expects: `{"errors":[{"detail":"..."}]}`.
fn registry_error(status: StatusCode, detail: impl Into<String>) -> Response {
    let body = serde_json::json!({ "errors": [{ "detail": detail.into() }] });
    (status, Json(body)).into_response()
}

async fn config_json(State(state): State<Arc<AppState>>) -> Response {
    Json(serde_json::json!({
        "dl": format!("{}/api/v1/crates", state.base_url),
        "api": state.base_url,
    }))
    .into_response()
}

/// Serves index files for crates we host; everything else is redirected to
/// the crates.io sparse index. The registry itself never talks to crates.io.
async fn index_or_passthrough(State(state): State<Arc<AppState>>, uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path().trim_start_matches('/').to_lowercase();
    if !is_index_path(&path) {
        return registry_error(StatusCode::NOT_FOUND, "not found");
    }
    match state.storage.get(&format!("index/{path}")).await {
        Ok(Some(data)) => {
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
        Ok(None) => Redirect::temporary(&format!("{CRATES_IO_INDEX}/{path}")).into_response(),
        Err(e) => {
            tracing::error!("storage error reading index {path}: {e:#}");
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
        return Redirect::temporary(&format!("{CRATES_IO_STATIC}/{name}/{name}-{version}.crate"))
            .into_response();
    }
    match state.storage.deliver_crate(&crate_key(&name, &version)).await {
        Ok(Some(CrateDelivery::Bytes(data))) => (
            [(header::CONTENT_TYPE, "application/octet-stream")],
            data,
        )
            .into_response(),
        Ok(Some(CrateDelivery::Redirect(url))) => Redirect::temporary(&url).into_response(),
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

    let _guard = state.publish_lock.lock().await;

    let index_key = format!("index/{}", index_rel_path(name));
    let mut entries = match state.storage.get(&index_key).await {
        Ok(Some(data)) => match parse_index_file(&data) {
            Ok(entries) => entries,
            Err(e) => {
                tracing::error!("corrupt index file {index_key}: {e:#}");
                return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "corrupt index file");
            }
        },
        Ok(None) => {
            return registry_error(
                StatusCode::NOT_FOUND,
                format!("crate `{name}` not found in the WASIX registry"),
            )
        }
        Err(e) => {
            tracing::error!("storage error reading {index_key}: {e:#}");
            return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
        }
    };

    let Some(entry) = entries.iter_mut().find(|e| e.vers == vers) else {
        return registry_error(
            StatusCode::NOT_FOUND,
            format!("version `{version}` of `{name}` not found"),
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
    if let Err(e) = state.storage.put(&index_key, rendered.into()).await {
        tracing::error!("storage error writing {index_key}: {e:#}");
        return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
    }

    tracing::info!("{} {name}@{version}", if yanked { "yanked" } else { "unyanked" });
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

async fn publish(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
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
    ];
    let entry = match to_index_entry(&request.metadata, &request.crate_file, &own_urls) {
        Ok(e) => e,
        Err(e) => return registry_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    };

    let _guard = state.publish_lock.lock().await;

    let index_key = format!("index/{}", index_rel_path(&entry.name));
    let mut entries = match state.storage.get(&index_key).await {
        Ok(Some(data)) => match parse_index_file(&data) {
            Ok(entries) => entries,
            Err(e) => {
                tracing::error!("corrupt index file {index_key}: {e:#}");
                return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "corrupt index file");
            }
        },
        Ok(None) => Vec::new(),
        Err(e) => {
            tracing::error!("storage error reading {index_key}: {e:#}");
            return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
        }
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

    // Crate file first: an index entry pointing at a missing tarball would
    // break consumers, the reverse is merely unreferenced data.
    let key = crate_key(&name, &vers.to_string());
    if let Err(e) = state.storage.put(&key, request.crate_file).await {
        tracing::error!("storage error writing {key}: {e:#}");
        return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
    }
    if let Err(e) = state.storage.put(&index_key, rendered.into()).await {
        tracing::error!("storage error writing {index_key}: {e:#}");
        return registry_error(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
    }

    tracing::info!("published {name}@{vers}");
    Json(serde_json::json!({
        "warnings": { "invalid_categories": [], "invalid_badges": [], "other": [] }
    }))
    .into_response()
}
