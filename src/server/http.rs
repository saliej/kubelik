//! HTTP endpoints of the Kubernetes API.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HeaderName, RETRY_AFTER};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Extension, Json, Router};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::watch;
use tracing::debug;

use super::{Certificates, metrics, openapi, resources, status};
use crate::agent::Access;
use crate::api::{ApiError, REVIEWS, Registry, Resource, Review, Types, USAGE_GROUP};
use crate::auth::access::{Action, Authorizer, Target, impersonate};
use crate::auth::tokens::{ISSUER, Issuer, KEYS_PATH};
use crate::auth::{Authority, Identity};
use crate::config::AddonsConfig;
use crate::datastore::{ResourceKey, Snapshots};
use crate::telemetry::{RequestKind, Telemetry};
use crate::upgrade::Updates;
use crate::usage::Meter;
use crate::{KUBERNETES_VERSION, VERSION, architecture};

/// Paths that clients can use without credentials.
const PUBLIC_PATHS: [&str; 4] = ["/healthz", "/livez", "/readyz", "/version"];
/// The largest accepted request body, as in upstream Kubernetes.
const MAX_BODY: usize = 3 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct AppState {
    pub(super) registry: Arc<Registry>,
    pub(super) authority: Authority,
    pub(super) authorizer: Arc<Authorizer>,
    /// Becomes true when the server stops.
    pub(super) stopping: watch::Receiver<bool>,
    /// Missing if this server does not run Pods.
    pub(super) access: Option<Access>,
    pub(super) meter: Arc<Meter>,
    pub(super) telemetry: Arc<Telemetry>,
    /// `None` if add-ons cannot run here.
    pub(super) addons: Option<AddonsConfig>,
    pub(super) snapshots: Snapshots,
    pub(super) certificates: watch::Receiver<Certificates>,
    /// The time of the snapshot that replaced a damaged datastore at the start.
    pub(super) recovered: Option<OffsetDateTime>,
    pub(super) data_dir: PathBuf,
    pub(super) updates: Arc<Updates>,
    pub(super) has_update_source: bool,
}

pub(super) fn router(state: AppState) -> Router {
    Router::new()
        .route("/livez", get("ok"))
        .route("/healthz", get(ready))
        .route("/readyz", get(ready))
        .route("/version", get(version))
        .route("/metrics", get(metrics::respond))
        .route(status::PATH, get(status::respond))
        .route("/.well-known/openid-configuration", get(issuer))
        .route(KEYS_PATH, get(keys))
        .route("/api", get(core_versions))
        .route("/api/", get(core_versions))
        .route("/api/v1", get(core_resources))
        .route("/api/v1/", get(core_resources))
        .route("/api/v1/{*path}", any(resources::handle))
        .route("/apis", get(groups))
        .route("/apis/", get(groups))
        .route("/apis/{group}", get(one_group))
        .route("/apis/{group}/", get(one_group))
        .route("/apis/{group}/{version}", get(group_resources))
        .route("/apis/{group}/{version}/", get(group_resources))
        .route("/apis/{group}/{version}/{*path}", any(resources::handle))
        .route("/openapi/v2", get(openapi::v2))
        .route("/openapi/v3", get(openapi::index))
        .route("/openapi/v3/api/v1", get(openapi::core))
        .route("/openapi/v3/apis/{group}/{version}", get(openapi::group))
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
    let types = state.registry.types();
    let (kind, start) = (kind_of(&types, &method, request.uri()), Instant::now());
    let telemetry = state.telemetry.clone();
    let count = |response: &Response| {
        // These last as long as the client wants.
        let is_long = kind.verb == "WATCH" || LONG.contains(&kind.subresource);
        let duration = (!is_long).then(|| start.elapsed());
        let status = response.status();
        // Anybody can send these, so that they must not need memory.
        if status == StatusCode::UNAUTHORIZED {
            telemetry.count_request(RequestKind::default(), status.as_u16(), None);
            return;
        }
        // Programs behind a proxy can answer with any number.
        let code = match status.canonical_reason() {
            Some(_) => status.as_u16(),
            None => status.as_u16() / 100 * 100,
        };
        telemetry.count_request(kind.clone(), code, duration);
    };
    // A client certificate takes precedence over a token.
    let mut identity = match bearer_token(&request) {
        Some(token) if identity.is_anonymous() => match identify(&state, token).await {
            Ok(Some(identity)) => Arc::new(identity),
            Ok(None) => {
                debug!(%method, path, "invalid token");
                let response = unauthorized();
                count(&response);
                return response;
            }
            Err(error) => return error.into_response(),
        },
        _ => identity,
    };
    let allowed = check(
        &state,
        identity.clone(),
        &method,
        request.uri().clone(),
        request.headers(),
    );
    let response = match allowed.await {
        Ok(user) => {
            identity = user.clone();
            request.extensions_mut().insert(user);
            next.run(request).await
        }
        Err(error) => error.into_response(),
    };
    count(&response);
    debug!(
        user = identity.user,
        %method,
        path,
        status = response.status().as_u16(),
        "request"
    );
    response
}

/// Subresources whose requests can take any time.
const LONG: [&str; 5] = ["attach", "exec", "log", "portforward", "proxy"];
const SUBRESOURCES: [&str; 6] = [
    "binding",
    "ephemeralcontainers",
    "eviction",
    "scale",
    "status",
    "token",
];

/// Sort a request into one of a limited number of kinds, whatever clients send.
fn kind_of(types: &Types, method: &Method, uri: &Uri) -> RequestKind {
    let action = resources::action(types, method, uri);
    let verb = match action.verb.as_str() {
        "create" | "post" => "POST",
        "delete" => "DELETE",
        "deletecollection" => "DELETECOLLECTION",
        "get" => "GET",
        "list" => "LIST",
        "patch" => "PATCH",
        "put" | "update" => "PUT",
        "watch" => "WATCH",
        _ => "OTHER",
    };
    let mut kind = RequestKind {
        verb,
        ..RequestKind::default()
    };
    if let Target::Resource {
        group, resource, ..
    } = &action.target
    {
        let (plural, subresource) = resource.split_once('/').unwrap_or((resource, ""));
        let mut groups = types.groups().into_iter();
        kind.group = groups.find(|name| name == group).unwrap_or_default();
        // For reviews and usage as well, which are not in the list of types.
        kind.version = Resource::version_of(kind.group);
        if let Some(found) = resources::shown(types, uri.path()) {
            (kind.resource, kind.version) = (found.plural, found.version());
        } else {
            let reviews = REVIEWS.iter().map(|review| review.plural);
            let mut names = reviews.chain(["nodes", "pods"]);
            kind.resource = names.find(|name| *name == plural).unwrap_or_default();
        }
        if !subresource.is_empty() {
            let mut known = LONG.into_iter().chain(SUBRESOURCES);
            kind.subresource = known.find(|name| *name == subresource).unwrap_or("other");
        }
    }
    kind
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

/// Check whether a request is allowed. Returns the user that it acts for.
async fn check(
    state: &AppState,
    identity: Arc<Identity>,
    method: &Method,
    uri: Uri,
    headers: &HeaderMap,
) -> Result<Arc<Identity>, ApiError> {
    let impersonated = impersonated(headers)?;
    if impersonated.is_none() && PUBLIC_PATHS.contains(&uri.path()) {
        return Ok(identity);
    }
    let action = resources::action(&state.registry.types(), method, &uri);
    let (registry, authorizer) = (state.registry.clone(), state.authorizer.clone());
    blocking(move || {
        let is_anonymous = identity.is_anonymous();
        let refuse = |error: ApiError| {
            // The client probably forgot its credentials.
            if error.code == 403 && is_anonymous {
                return ApiError::new(401, "Unauthorized", "Unauthorized");
            }
            error
        };
        let mut user = identity;
        if let Some((impersonated, needed)) = impersonated {
            for action in needed {
                let result = authorizer.check(&registry, &user, &action);
                result.map_err(refuse)?;
            }
            user = Arc::new(impersonated);
        }
        let result = authorizer.check(&registry, &user, &action);
        result.map_err(refuse)?;
        Ok(user)
    })
    .await
}

/// The user that a client wants to act for (`kubectl --as`), and the permissions this needs.
fn impersonated(headers: &HeaderMap) -> Result<Option<(Identity, Vec<Action>)>, ApiError> {
    let invalid = |detail: &str| ApiError::bad_request(format!("impersonation: {detail}"));
    let all = |name: &str| {
        let values = headers.get_all(name).iter().map(|value| value.to_str());
        let values = values.map(|value| value.map(str::to_owned));
        values
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| invalid("the headers must be text"))
    };
    let (users, uids) = (all("impersonate-user")?, all("impersonate-uid")?);
    let groups = all("impersonate-group")?;
    let mut names = headers.keys().map(HeaderName::as_str);
    if names.any(|name| name.starts_with("impersonate-extra-")) {
        return Err(invalid("extra information is not supported"));
    }
    match (users.as_slice(), uids.as_slice()) {
        ([], []) if groups.is_empty() => Ok(None),
        ([user], uid) if !user.is_empty() && uid.len() <= 1 => {
            let uid = uid.first().map_or("", String::as_str);
            Ok(Some(impersonate(user, uid, groups)))
        }
        _ => Err(invalid("exactly one user is required")),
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

/// The key only changes together with the state of the server.
const ISSUER_CACHE: (HeaderName, &str) = (CACHE_CONTROL, "public, max-age=3600");

async fn issuer() -> Response {
    ([ISSUER_CACHE], Json(Issuer::configuration())).into_response()
}

async fn keys(State(state): State<AppState>) -> Response {
    let headers = [ISSUER_CACHE, (CONTENT_TYPE, "application/jwk-set+json")];
    (headers, state.authority.tokens.keys().to_string()).into_response()
}

async fn core_versions() -> Json<Value> {
    Json(json!({
        "kind": "APIVersions",
        "versions": ["v1"],
        "serverAddressByClientCIDRs": [],
    }))
}

async fn core_resources(State(state): State<AppState>) -> Json<Value> {
    Json(resource_list(&state.registry.types(), "", "v1"))
}

async fn group_resources(
    State(state): State<AppState>,
    Path((group, version)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let types = state.registry.types();
    check_version(&types, &group, &version)?;
    Ok(Json(resource_list(&types, &group, &version)))
}

fn resource_list(types: &Types, group: &str, version: &str) -> Value {
    let resources: Vec<_> = types
        .in_version(group, version)
        .flat_map(Resource::discovery)
        .chain(Review::in_group(group).map(Review::discovery))
        .chain(measured(group))
        .collect();
    json!({
        "kind": "APIResourceList",
        "groupVersion": if group.is_empty() {
            version.to_owned()
        } else {
            format!("{group}/{version}")
        },
        "resources": resources,
    })
}

/// Entries for what is measured instead of stored.
fn measured(group: &str) -> impl Iterator<Item = Value> {
    let is_measured = group == USAGE_GROUP;
    let types = [
        ("nodes", "NodeMetrics", false),
        ("pods", "PodMetrics", true),
    ];
    let types = types.into_iter().filter(move |_| is_measured);
    types.map(|(name, kind, namespaced)| {
        json!({
            "name": name,
            "singularName": "",
            "namespaced": namespaced,
            "kind": kind,
            "verbs": ["get", "list"],
        })
    })
}

/// Fail if the group does not exist in this version.
pub(super) fn check_version(types: &Types, group: &str, version: &str) -> Result<(), ApiError> {
    if types.versions(group).contains(&version) {
        Ok(())
    } else {
        Err(ApiError::unknown_path())
    }
}

async fn groups(State(state): State<AppState>) -> Json<Value> {
    let types = state.registry.types();
    let groups = types.groups().into_iter();
    let groups: Vec<_> = groups.map(|group| describe_group(&types, group)).collect();
    Json(json!({
        "kind": "APIGroupList",
        "apiVersion": "v1",
        "groups": groups,
    }))
}

async fn one_group(
    State(state): State<AppState>,
    Path(group): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let types = state.registry.types();
    if types.versions(&group).is_empty() {
        return Err(ApiError::unknown_path());
    }
    let mut description = describe_group(&types, &group);
    description["kind"] = "APIGroup".into();
    description["apiVersion"] = "v1".into();
    Ok(Json(description))
}

fn describe_group(types: &Types, group: &str) -> Value {
    let versions = types.versions(group).into_iter().map(|version| {
        json!({
            "groupVersion": format!("{group}/{version}"),
            "version": version,
        })
    });
    let versions: Vec<_> = versions.collect();
    json!({
        "name": group,
        "versions": versions,
        "preferredVersion": versions.first(),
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
        let details = self.details.as_ref();
        let seconds = details.and_then(|details| details["retryAfterSeconds"].as_u64());
        let retry = seconds.map(|seconds| [(RETRY_AFTER, seconds.to_string())]);
        (code, retry, Json(self.to_status())).into_response()
    }
}
