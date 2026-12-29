//! HTTP endpoints of the Kubernetes API.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde_json::{Value, json};
use tracing::{debug, error};

use super::tls::Identity;
use crate::datastore::{ResourceKey, Store};
use crate::{KUBERNETES_VERSION, VERSION};

/// Paths that clients can use without credentials.
const PUBLIC_PATHS: [&str; 4] = ["/healthz", "/livez", "/readyz", "/version"];
/// Paths that every authenticated client can use, to find out what the server offers.
const DISCOVERY_PATHS: [&str; 2] = ["/api", "/apis"];

pub(super) fn router(store: Store) -> Router {
    Router::new()
        .route("/livez", get("ok"))
        .route("/healthz", get(ready))
        .route("/readyz", get(ready))
        .route("/version", get(version))
        .route("/api", get(core_versions))
        .route("/apis", get(groups))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(from_fn(authorize))
        .with_state(store)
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
        ApiError::forbidden(format!("user {:?} cannot use path {path:?}", identity.user))
            .into_response()
    } else {
        ApiError::unauthorized().into_response()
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
async fn ready(State(store): State<Store>) -> Result<&'static str, ApiError> {
    let probe = ResourceKey::new("", "namespaces", "", "default");
    match tokio::task::spawn_blocking(move || store.get(&probe)).await {
        Ok(Ok(_)) => Ok("ok"),
        Ok(Err(error)) => Err(ApiError::internal(&error)),
        Err(error) => Err(ApiError::internal(&error)),
    }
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

/// No version is listed while there are no resources, because kubectl rejects empty versions.
async fn core_versions() -> Json<Value> {
    Json(json!({
        "kind": "APIVersions",
        "versions": [],
        "serverAddressByClientCIDRs": [],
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
    ApiError {
        code: StatusCode::NOT_FOUND,
        reason: "NotFound",
        message: "the server could not find the requested resource".to_owned(),
    }
}

async fn method_not_allowed() -> ApiError {
    ApiError {
        code: StatusCode::METHOD_NOT_ALLOWED,
        reason: "MethodNotAllowed",
        message: "the server does not allow this method on the requested resource".to_owned(),
    }
}

/// An error that is sent as a Kubernetes `Status` object.
struct ApiError {
    code: StatusCode,
    reason: &'static str,
    message: String,
}

impl ApiError {
    fn unauthorized() -> Self {
        Self {
            code: StatusCode::UNAUTHORIZED,
            reason: "Unauthorized",
            message: "Unauthorized".to_owned(),
        }
    }

    fn forbidden(message: String) -> Self {
        Self {
            code: StatusCode::FORBIDDEN,
            reason: "Forbidden",
            message: format!("forbidden: {message}"),
        }
    }

    /// Log the details, which can contain local paths, and hide them from the client.
    fn internal(source: &dyn std::error::Error) -> Self {
        error!("request failed: {source}");
        Self {
            code: StatusCode::INTERNAL_SERVER_ERROR,
            reason: "InternalError",
            message: "internal error; see the server log".to_owned(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = json!({
            "kind": "Status",
            "apiVersion": "v1",
            "metadata": {},
            "status": "Failure",
            "message": self.message,
            "reason": self.reason,
            "code": self.code.as_u16(),
        });
        (self.code, Json(status)).into_response()
    }
}
