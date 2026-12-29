//! HTTP endpoints of the Kubernetes API.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Extension, Json, Router};
use serde_json::{Value, json};
use tokio::sync::watch;
use tracing::debug;

use super::tls::Identity;
use super::{openapi, resources};
use crate::api::{ApiError, RESOURCES, Registry};
use crate::datastore::ResourceKey;
use crate::{KUBERNETES_VERSION, VERSION};

/// Paths that clients can use without credentials.
const PUBLIC_PATHS: [&str; 4] = ["/healthz", "/livez", "/readyz", "/version"];
/// Paths that every authenticated client can use, to find out what the server offers.
const DISCOVERY_PATHS: [&str; 5] = [
    "/api",
    "/api/v1",
    "/apis",
    "/openapi/v3",
    "/openapi/v3/api/v1",
];
/// The largest accepted request body, as in upstream Kubernetes.
const MAX_BODY: usize = 3 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct AppState {
    pub(super) registry: Arc<Registry>,
    /// Becomes true when the server stops.
    pub(super) stopping: watch::Receiver<bool>,
}

pub(super) fn router(registry: Arc<Registry>, stopping: watch::Receiver<bool>) -> Router {
    Router::new()
        .route("/livez", get("ok"))
        .route("/healthz", get(ready))
        .route("/readyz", get(ready))
        .route("/version", get(version))
        .route("/api", get(core_versions))
        .route("/api/v1", get(core_resources))
        .route("/api/v1/{*path}", any(resources::handle))
        .route("/apis", get(groups))
        .route("/openapi/v3", get(openapi::index))
        .route("/openapi/v3/api/v1", get(openapi::core))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(from_fn(authorize))
        .with_state(AppState { registry, stopping })
}

/// Check permissions and log the request.
async fn authorize(
    Extension(identity): Extension<Arc<Identity>>,
    request: Request,
    next: Next,
) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let response = if is_allowed(&identity, &path) {
        next.run(request).await
    } else if identity.is_in("system:authenticated") {
        let message = format!(
            "forbidden: user {:?} cannot use path {path:?}",
            identity.user
        );
        ApiError::new(403, "Forbidden", message).into_response()
    } else {
        ApiError::new(401, "Unauthorized", "Unauthorized").into_response()
    };
    debug!(
        user = identity.user,
        %method,
        path,
        status = response.status().as_u16(),
        "request"
    );
    response
}

/// Fixed rules until RBAC is implemented.
fn is_allowed(identity: &Identity, path: &str) -> bool {
    PUBLIC_PATHS.contains(&path)
        || identity.is_in("system:masters")
        || (identity.is_in("system:authenticated") && DISCOVERY_PATHS.contains(&path))
}

/// Ready as long as the datastore can be read.
async fn ready(State(state): State<AppState>) -> Result<&'static str, ApiError> {
    let probe = ResourceKey::new("", "namespaces", "", "default");
    blocking(move || Ok(state.registry.store().get(&probe).map(|_| "ok")?)).await
}

/// Run a datastore operation without blocking other requests.
pub(super) async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(operation)
        .await
        .unwrap_or_else(|error| Err(ApiError::internal(&error)))
}

async fn version() -> Json<Value> {
    let mut parts = KUBERNETES_VERSION.split('.');
    Json(json!({
        "major": parts.next(),
        "minor": parts.next(),
        "gitVersion": format!("v{KUBERNETES_VERSION}+konex-{VERSION}"),
        "gitCommit": "",
        "gitTreeState": "",
        "buildDate": "",
        "goVersion": "",
        "compiler": "rustc",
        "platform": format!("linux/{}", architecture()),
    }))
}

/// The architecture in the notation of Kubernetes.
fn architecture() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

async fn core_versions() -> Json<Value> {
    Json(json!({
        "kind": "APIVersions",
        "versions": ["v1"],
        "serverAddressByClientCIDRs": [],
    }))
}

async fn core_resources() -> Json<Value> {
    let resources: Vec<_> = RESOURCES
        .iter()
        .flat_map(|resource| resource.discovery())
        .collect();
    Json(json!({
        "kind": "APIResourceList",
        "groupVersion": "v1",
        "resources": resources,
    }))
}

async fn groups() -> Json<Value> {
    Json(json!({
        "kind": "APIGroupList",
        "apiVersion": "v1",
        "groups": [],
    }))
}

async fn not_found() -> ApiError {
    ApiError::unknown_path()
}

async fn method_not_allowed() -> ApiError {
    ApiError::method_not_allowed()
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let code = StatusCode::from_u16(self.code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (code, Json(self.to_status())).into_response()
    }
}
