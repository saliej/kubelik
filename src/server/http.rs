//! HTTP endpoints of the Kubernetes API.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Extension, Json, Router};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::watch;
use tracing::debug;

use super::{openapi, resources, reviews};
use crate::agent::Access;
use crate::api::{API_VERSION, ApiError, Registry, Resource, Review};
use crate::auth::tokens::ISSUER;
use crate::auth::{Authority, Identity};
use crate::datastore::ResourceKey;
use crate::{KUBERNETES_VERSION, VERSION, architecture};

/// Paths that clients can use without credentials.
const PUBLIC_PATHS: [&str; 4] = ["/healthz", "/livez", "/readyz", "/version"];
/// The largest accepted request body, as in upstream Kubernetes.
const MAX_BODY: usize = 3 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct AppState {
    pub(super) registry: Arc<Registry>,
    pub(super) authority: Authority,
    /// Becomes true when the server stops.
    pub(super) stopping: watch::Receiver<bool>,
    /// Missing if this server does not run Pods.
    pub(super) access: Option<Access>,
}

pub(super) fn router(state: AppState) -> Router {
    Router::new()
        .route("/livez", get("ok"))
        .route("/healthz", get(ready))
        .route("/readyz", get(ready))
        .route("/version", get(version))
        .route("/api", get(core_versions))
        .route("/api/v1", get(core_resources))
        .route("/api/v1/{*path}", any(resources::handle))
        .route("/apis", get(groups))
        .route("/apis/{group}", get(one_group))
        .route("/apis/{group}/v1", get(group_resources))
        .route("/apis/{group}/v1/{*path}", any(resources::handle))
        .route("/openapi/v3", get(openapi::index))
        .route("/openapi/v3/api/v1", get(openapi::core))
        .route("/openapi/v3/apis/{group}/v1", get(openapi::group))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(from_fn_with_state(state.clone(), authorize))
        .with_state(state)
}

/// Find out who sends a request, check permissions, and log the request.
async fn authorize(
    State(state): State<AppState>,
    Extension(identity): Extension<Arc<Identity>>,
    mut request: Request,
    next: Next,
) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    // A client certificate takes precedence over a token.
    let identity = match bearer_token(&request) {
        Some(token) if identity.is_anonymous() => match identify(&state, token).await {
            Ok(Some(identity)) => Arc::new(identity),
            Ok(None) => {
                debug!(%method, path, "invalid token");
                return unauthorized();
            }
            Err(error) => return error.into_response(),
        },
        _ => identity,
    };
    request.extensions_mut().insert(identity.clone());
    let response = if is_allowed(&identity, &path) {
        next.run(request).await
    } else if !identity.is_anonymous() {
        let message = format!(
            "forbidden: user {:?} cannot use path {path:?}",
            identity.user
        );
        ApiError::new(403, "Forbidden", message).into_response()
    } else {
        unauthorized()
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

fn unauthorized() -> Response {
    ApiError::new(401, "Unauthorized", "Unauthorized").into_response()
}

fn bearer_token(request: &Request) -> Option<String> {
    let value = request.headers().get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.trim().split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then(|| token.to_owned())
}

async fn identify(state: &AppState, token: String) -> Result<Option<Identity>, ApiError> {
    let (registry, tokens) = (state.registry.clone(), state.authority.tokens.clone());
    blocking(move || {
        let audiences = [ISSUER.to_owned()];
        let found = tokens.identify(&registry, &token, &audiences, OffsetDateTime::now_utc())?;
        Ok(found.map(|(identity, _)| identity))
    })
    .await
}

/// Fixed rules until RBAC is implemented.
fn is_allowed(identity: &Identity, path: &str) -> bool {
    PUBLIC_PATHS.contains(&path)
        || identity.is_in("system:masters")
        || (!identity.is_anonymous() && (is_discovery(path) || path == reviews::WHO_AM_I))
}

/// Every authenticated client may find out what the server offers.
fn is_discovery(path: &str) -> bool {
    let segments: Vec<_> = path.split('/').skip(1).collect();
    match segments.as_slice() {
        ["api"] | ["api", _] | ["apis"] | ["apis", _] | ["apis", _, _] => {
            segments.iter().all(|segment| !segment.is_empty())
        }
        ["openapi", "v3", ..] => true,
        _ => false,
    }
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

async fn core_versions() -> Json<Value> {
    Json(json!({
        "kind": "APIVersions",
        "versions": ["v1"],
        "serverAddressByClientCIDRs": [],
    }))
}

async fn core_resources() -> Json<Value> {
    Json(resource_list(""))
}

async fn group_resources(Path(group): Path<String>) -> Result<Json<Value>, ApiError> {
    check_group(&group)?;
    Ok(Json(resource_list(&group)))
}

fn resource_list(group: &str) -> Value {
    let resources: Vec<_> = Resource::in_group(group)
        .flat_map(Resource::discovery)
        .chain(Review::in_group(group).map(Review::discovery))
        .collect();
    json!({
        "kind": "APIResourceList",
        "groupVersion": Resource::group_version(group),
        "resources": resources,
    })
}

/// Fail if the group does not exist. The core group is not found by its empty name.
pub(super) fn check_group(group: &str) -> Result<(), ApiError> {
    if Resource::groups().contains(&group) {
        Ok(())
    } else {
        Err(ApiError::unknown_path())
    }
}

async fn groups() -> Json<Value> {
    let groups: Vec<_> = Resource::groups().into_iter().map(describe_group).collect();
    Json(json!({
        "kind": "APIGroupList",
        "apiVersion": "v1",
        "groups": groups,
    }))
}

async fn one_group(Path(group): Path<String>) -> Result<Json<Value>, ApiError> {
    check_group(&group)?;
    let mut description = describe_group(&group);
    description["kind"] = "APIGroup".into();
    description["apiVersion"] = "v1".into();
    Ok(Json(description))
}

fn describe_group(group: &str) -> Value {
    let version = json!({
        "groupVersion": Resource::group_version(group),
        "version": API_VERSION,
    });
    json!({
        "name": group,
        "versions": [version],
        "preferredVersion": version,
    })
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
