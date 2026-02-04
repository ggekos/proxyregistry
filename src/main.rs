//! Docker Registry HTTP API V2 proxy with filesystem cache.
//!
//! Proxies pull requests to an upstream registry and caches manifests and blobs locally.

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use clap::Parser;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::fs;
use tracing::{debug, error, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

/// Docker Registry V2 proxy with pull-through cache
#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// Upstream registry URL (e.g. https://registry-1.docker.io)
    #[arg(long, default_value = "https://registry-1.docker.io")]
    upstream: String,

    /// Directory for caching manifests and blobs
    #[arg(long, default_value = "./registry-cache")]
    cache_dir: PathBuf,

    /// Listen address
    #[arg(long, default_value = "0.0.0.0:5000")]
    listen: String,
}

#[derive(Clone)]
struct AppState {
    upstream: String,
    cache_dir: PathBuf,
    client: reqwest::Client,
}

fn sanitize_for_path(s: &str) -> String {
    s.replace(['/', ':'], "_")
}

fn digest_sha256(body: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(body);
    format!("sha256:{:x}", hasher.finalize())
}

impl AppState {
    fn blob_cache_path(&self, digest: &str) -> PathBuf {
        let parts: Vec<&str> = digest.splitn(2, ':').collect();
        let (algo, hex) = if parts.len() == 2 {
            (parts[0], parts[1])
        } else {
            ("sha256", digest)
        };
        self.cache_dir.join("blobs").join(algo).join(hex)
    }

    fn manifest_cache_path(&self, name: &str, reference: &str) -> PathBuf {
        self.cache_dir
            .join("manifests")
            .join(sanitize_for_path(name))
            .join(sanitize_for_path(reference))
    }

    fn manifest_meta_path(&self, name: &str, reference: &str) -> PathBuf {
        self.cache_dir
            .join("manifests")
            .join(sanitize_for_path(name))
            .join(format!("{}_content_type", sanitize_for_path(reference)))
    }

    async fn get_cached_blob(&self, digest: &str) -> Option<(Vec<u8>, u64)> {
        let path = self.blob_cache_path(digest);
        match fs::read(&path).await {
            Ok(data) => Some((data.clone(), data.len() as u64)),
            Err(_) => None,
        }
    }

    async fn put_cached_blob(&self, digest: &str, data: &[u8]) -> std::io::Result<()> {
        let path = self.blob_cache_path(digest);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await?;
        }
        fs::write(&path, data).await
    }

    async fn get_cached_manifest(&self, name: &str, reference: &str) -> Option<(Vec<u8>, String)> {
        let path = self.manifest_cache_path(name, reference);
        let meta_path = self.manifest_meta_path(name, reference);
        let body = fs::read(&path).await.ok()?;
        let content_type = fs::read_to_string(&meta_path).await.unwrap_or_else(|_| {
            "application/vnd.docker.distribution.manifest.v2+json".to_string()
        });
        Some((body, content_type))
    }

    async fn put_cached_manifest(
        &self,
        name: &str,
        reference: &str,
        body: &[u8],
        content_type: &str,
    ) -> std::io::Result<()> {
        let path = self.manifest_cache_path(name, reference);
        let meta_path = self.manifest_meta_path(name, reference);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await?;
        }
        fs::write(&path, body).await?;
        fs::write(&meta_path, content_type).await
    }

    fn upstream_url(&self, path: &str) -> String {
        let base = self.upstream.trim_end_matches('/');
        format!("{}{}", base, path)
    }
}

static DOCKER_CONTENT_DIGEST: HeaderName = HeaderName::from_static("docker-content-digest");
static DOCKER_DISTRIBUTION_API_VERSION: HeaderName =
    HeaderName::from_static("docker-distribution-api-version");

/// Returns true if the header value is safe to forward to reqwest (no NUL or other control chars).
fn header_value_safe(value: &HeaderValue) -> bool {
    value.as_bytes().iter().all(|&b| b >= 32 && b != 127)
}

fn forward_request_headers(headers: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for name in [header::AUTHORIZATION, header::ACCEPT, header::RANGE] {
        if let Some(v) = headers.get(&name) {
            if header_value_safe(v) {
                out.insert(name, v.clone());
            }
        }
    }
    out
}

fn copy_response_headers(from: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for name in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        DOCKER_CONTENT_DIGEST.clone(),
        DOCKER_DISTRIBUTION_API_VERSION.clone(),
        header::ETAG,
        header::ACCEPT_RANGES,
        header::CONTENT_RANGE,
        header::WWW_AUTHENTICATE,
        header::LINK,
    ] {
        if let Some(v) = from.get(&name) {
            out.insert(name, v.clone());
        }
    }
    out
}

async fn handle_v2_base() -> impl IntoResponse {
    let mut headers = HeaderMap::new();
    headers.insert(DOCKER_DISTRIBUTION_API_VERSION.clone(), HeaderValue::from_static("registry/2.0"));
    (StatusCode::OK, headers, ())
}

/// Parse path like "/v2/library/ubuntu/manifests/latest" -> Some(("library/ubuntu", "latest", "manifests"))
fn parse_manifest_path(path: &str) -> Option<(String, String)> {
    let path = path.strip_prefix("/v2/")?.trim_end_matches('/');
    let mut parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 4 {
        return None;
    }
    let last = parts.pop()?;
    let penultimate = parts.pop()?;
    if penultimate != "manifests" {
        return None;
    }
    let name = parts.join("/");
    Some((name, last.to_string()))
}

/// Parse path like "/v2/library/ubuntu/blobs/sha256:abc..." -> Some(("library/ubuntu", "sha256:abc..."))
fn parse_blob_path(path: &str) -> Option<(String, String)> {
    let path = path.strip_prefix("/v2/")?.trim_end_matches('/');
    let mut parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 4 {
        return None;
    }
    let digest = parts.pop()?;
    let blob = parts.pop()?;
    if blob != "blobs" {
        return None;
    }
    let name = parts.join("/");
    Some((name, digest.to_string()))
}

async fn handle_get_manifest(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Response {
    let path = request.uri().path();
    let (name, reference) = match parse_manifest_path(path) {
        Some(p) => p,
        None => return StatusCode::NOT_FOUND.into_response(),
    };

    if let Some((body, content_type)) = state.get_cached_manifest(&name, &reference).await {
        debug!("manifest cache hit: {} {}", name, reference);
        let digest = digest_sha256(&body);
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, content_type.parse().unwrap());
        headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&body.len().to_string()).unwrap(),
        );
        headers.insert(
            DOCKER_CONTENT_DIGEST.clone(),
            HeaderValue::from_str(&digest).unwrap_or_else(|_| HeaderValue::from_static("")),
        );
        headers.insert(DOCKER_DISTRIBUTION_API_VERSION.clone(), HeaderValue::from_static("registry/2.0"));
        return (StatusCode::OK, headers, body).into_response();
    }

    let url = state.upstream_url(path);
    let forward_headers = forward_request_headers(request.headers());
    let resp = match state.client.get(&url).headers(forward_headers).send().await {
        Ok(r) => r,
        Err(e) => {
            log_upstream_error("upstream request failed", &e);
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    let status = resp.status();
    let headers = copy_response_headers(resp.headers());
    let body = match resp.bytes().await {
        Ok(b) => b.to_vec(),
        Err(e) => {
            log_upstream_error("upstream body read failed", &e);
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };

    if status.is_success() {
        let content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/vnd.docker.distribution.manifest.v2+json")
            .to_string();
        if let Err(e) = state.put_cached_manifest(&name, &reference, &body, &content_type).await {
            warn!("failed to cache manifest: {}", e);
        }
    }

    (status, headers, body).into_response()
}

async fn handle_head_manifest(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Response {
    let path = request.uri().path();
    let (name, reference) = match parse_manifest_path(path) {
        Some(p) => p,
        None => return StatusCode::NOT_FOUND.into_response(),
    };

    if let Some((body, content_type)) = state.get_cached_manifest(&name, &reference).await {
        debug!("manifest HEAD cache hit: {} {}", name, reference);
        let digest = digest_sha256(&body);
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, content_type.parse().unwrap());
        headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&body.len().to_string()).unwrap(),
        );
        headers.insert(
            DOCKER_CONTENT_DIGEST.clone(),
            HeaderValue::from_str(&digest).unwrap_or_else(|_| HeaderValue::from_static("")),
        );
        headers.insert(DOCKER_DISTRIBUTION_API_VERSION.clone(), HeaderValue::from_static("registry/2.0"));
        return (StatusCode::OK, headers, Body::empty()).into_response();
    }

    let url = state.upstream_url(path);
    let forward_headers = forward_request_headers(request.headers());
    let resp = match state.client.head(&url).headers(forward_headers).send().await {
        Ok(r) => r,
        Err(e) => {
            log_upstream_error("upstream HEAD failed", &e);
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    let status = resp.status();
    let headers = copy_response_headers(resp.headers());
    (status, headers, Body::empty()).into_response()
}

async fn handle_get_blob(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Response {
    let path = request.uri().path();
    let (_name, digest) = match parse_blob_path(path) {
        Some(p) => p,
        None => return StatusCode::NOT_FOUND.into_response(),
    };

    if let Some((body, len)) = state.get_cached_blob(&digest).await {
        debug!("blob cache hit: {}", digest);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&len.to_string()).unwrap(),
        );
        if let Ok(h) = HeaderValue::from_str(&digest) {
            headers.insert(DOCKER_CONTENT_DIGEST.clone(), h);
        }
        headers.insert(DOCKER_DISTRIBUTION_API_VERSION.clone(), HeaderValue::from_static("registry/2.0"));
        return (StatusCode::OK, headers, body).into_response();
    }

    let url = state.upstream_url(path);
    let forward_headers = forward_request_headers(request.headers());
    let mut upstream_req = state.client.get(&url).headers(forward_headers);
    if let Some(range) = request.headers().get(header::RANGE) {
        upstream_req = upstream_req.header(header::RANGE, range);
    }
    let resp = match upstream_req.send().await {
        Ok(r) => r,
        Err(e) => {
            log_upstream_error("upstream blob request failed", &e);
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };

    // Handle redirect (e.g. Docker Hub CDN)
    let status = resp.status();
    if status.is_redirection() {
        if let Some(loc) = resp.headers().get(header::LOCATION) {
            let loc_str = loc.to_str().unwrap_or("");
            let redirect_resp = match state.client.get(loc_str).send().await {
                Ok(r) => r,
                Err(e) => {
                    error!("redirect fetch failed: {}", e);
                    return StatusCode::BAD_GATEWAY.into_response();
                }
            };
            let r_status = redirect_resp.status();
            let r_headers = copy_response_headers(redirect_resp.headers());
            let r_body = match redirect_resp.bytes().await {
                Ok(b) => b.to_vec(),
                Err(e) => {
                    log_upstream_error("redirect body read failed", &e);
                    return StatusCode::BAD_GATEWAY.into_response();
                }
            };
            if r_status.is_success() && r_body.len() > 0 {
                if let Err(e) = state.put_cached_blob(&digest, &r_body).await {
                    warn!("failed to cache blob: {}", e);
                }
            }
            return (r_status, r_headers, r_body).into_response();
        }
    }

    let headers = copy_response_headers(resp.headers());
    let body = match resp.bytes().await {
        Ok(b) => b.to_vec(),
        Err(e) => {
            error!("upstream body read failed: {}", e);
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };

    if status.is_success() && !body.is_empty() {
        if let Err(e) = state.put_cached_blob(&digest, &body).await {
            warn!("failed to cache blob: {}", e);
        }
    }

    (status, headers, body).into_response()
}

async fn handle_head_blob(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Response {
    let path = request.uri().path();
    let (_name, digest) = match parse_blob_path(path) {
        Some(p) => p,
        None => return StatusCode::NOT_FOUND.into_response(),
    };

    if let Some((_, len)) = state.get_cached_blob(&digest).await {
        debug!("blob HEAD cache hit: {}", digest);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&len.to_string()).unwrap(),
        );
        headers.insert(
            DOCKER_CONTENT_DIGEST.clone(),
            HeaderValue::from_str(&digest).unwrap_or_else(|_| HeaderValue::from_static("")),
        );
        headers.insert(DOCKER_DISTRIBUTION_API_VERSION.clone(), HeaderValue::from_static("registry/2.0"));
        return (StatusCode::OK, headers, Body::empty()).into_response();
    }

    let url = state.upstream_url(path);
    let forward_headers = forward_request_headers(request.headers());
    let resp = match state.client.head(&url).headers(forward_headers).send().await {
        Ok(r) => r,
        Err(e) => {
            log_upstream_error("upstream blob HEAD failed", &e);
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    let status = resp.status();
    let headers = copy_response_headers(resp.headers());
    (status, headers, Body::empty()).into_response()
}

/// Proxy pass-through for tags/list, _catalog, etc.
async fn handle_proxy(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Response {
    let path = request.uri().path();
    let query = request.uri().query().unwrap_or("");
    let path_and_query = if query.is_empty() {
        path.to_string()
    } else {
        format!("{}?{}", path, query)
    };
    let url = state.upstream_url(&path_and_query);
    let method = request.method().clone();
    let forward_headers = forward_request_headers(request.headers());

    let mut upstream_req = match method.as_str() {
        "GET" => state.client.get(&url),
        "HEAD" => state.client.head(&url),
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    };
    upstream_req = upstream_req.headers(forward_headers);

    let resp = match upstream_req.send().await {
        Ok(r) => r,
        Err(e) => {
            log_upstream_error("upstream proxy failed", &e);
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    let status = resp.status();
    let headers = copy_response_headers(resp.headers());
    let body = match resp.bytes().await {
        Ok(b) => b.to_vec(),
        Err(e) => {
            log_upstream_error("upstream body read failed", &e);
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    (status, headers, body).into_response()
}

/// Log reqwest error and its cause chain (builder error often hides the real reason).
fn log_upstream_error(context: &str, e: &reqwest::Error) {
    error!("{}: {}", context, e);
    let mut source = e.source();
    while let Some(s) = source {
        error!("  cause: {}", s);
        source = s.source();
    }
}

/// Dispatch request to the right handler based on path
async fn handle_registry(
    State(state): State<Arc<AppState>>,
    request: Request,
) -> Response {
    let path = request.uri().path();
    let method = request.method().as_str();

    // /v2/ -> version check
    if path == "/v2" || path == "/v2/" {
        return handle_v2_base().await.into_response();
    }

    // /v2/.../manifests/... -> manifest (get or head)
    if path.contains("/manifests/") {
        return match method {
            "GET" => handle_get_manifest(State(state), request).await,
            "HEAD" => handle_head_manifest(State(state), request).await,
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        };
    }

    // /v2/.../blobs/... -> blob (get or head)
    if path.contains("/blobs/") {
        return match method {
            "GET" => handle_get_blob(State(state), request).await,
            "HEAD" => handle_head_blob(State(state), request).await,
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        };
    }

    // /v2/_catalog, /v2/.../tags/list -> proxy
    handle_proxy(State(state), request).await
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()),
        ))
        .with(tracing_subscriber::fmt::layer())
        .init();

    let args = Args::parse();
    fs::create_dir_all(&args.cache_dir).await?;

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("proxyregistry/0.1.0 (Docker Registry V2 proxy)")
        .build()?;

    let state = Arc::new(AppState {
        upstream: args.upstream.clone(),
        cache_dir: args.cache_dir.clone(),
        client,
    });

    let app = Router::new()
        .route("/v2", get(handle_v2_base))
        .route("/v2/*path", get(handle_registry).head(handle_registry));

    let listener = tokio::net::TcpListener::bind(&args.listen).await?;
    info!(
        "Docker registry proxy listening on {} (upstream: {}, cache: {:?})",
        args.listen, args.upstream, args.cache_dir
    );
    axum::serve(listener, app.with_state(state)).await?;
    Ok(())
}
