//! HTTP endpoints of the Kubernetes API.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HOST, HeaderName, ORIGIN, RETRY_AFTER, UPGRADE,
    USER_AGENT,
};

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Extension, Json, Router};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::watch;
use tracing::debug;

use super::aggregation::{self, Aggregator};
use super::audit::{Audit, Failure};
use super::{Certificates, discovery, metrics, openapi, resources, status};
use crate::agent::Access;
use crate::api::{ApiError, REVIEWS, Registry, Resource, Types};
use crate::audit::Notes;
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
    pub(super) audit: Option<Arc<Audit>>,
    pub(super) aggregator: Arc<Aggregator>,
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
        .route("/api", get(discovery::core_versions))
        .route("/api/", get(discovery::core_versions))
        .route("/api/v1", get(discovery::core_resources))
        .route("/api/v1/", get(discovery::core_resources))
        .route("/api/v1/{*path}", any(resources::handle))
        .route("/apis", get(discovery::groups))
        .route("/apis/", get(discovery::groups))
        .route("/apis/{group}", get(discovery::one_group))
        .route("/apis/{group}/", get(discovery::one_group))
        .route("/apis/{group}/{version}", get(discovery::group_resources))
        .route("/apis/{group}/{version}/", get(discovery::group_resources))
        .route("/apis/{group}/{version}/{*path}", any(resources::handle))
        .route("/openapi/v2", get(openapi::v2))
        .route("/openapi/v3", get(openapi::index))
        .route("/openapi/v3/api/v1", get(openapi::core))
        .route("/openapi/v3/apis/{group}/{version}", get(openapi::group))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(from_fn_with_state(state.clone(), aggregation::route))
        .layer(from_fn_with_state(state.clone(), authorize))
        .with_state(state)
}

/// Find out who sends a request, check permissions, and log the request.
async fn authorize(
    State(state): State<AppState>,
    Extension(identity): Extension<Arc<Identity>>,
    request: Request,
    next: Next,
) -> Response {
    let is_read = [Method::GET, Method::HEAD, Method::OPTIONS].contains(request.method());
    let last = request.uri().path().rsplit('/').next();
    let is_session = last.is_some_and(|name| SESSIONS.contains(&name));
    let work = handle(state, identity, request, next);
    if is_read && !is_session {
        return work.await;
    }
    // A client that closes the connection must not be able to hide a change from the audit log.
    match tokio::spawn(work).await {
        Ok(response) => response,
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(error) => ApiError::internal(&error).into_response(),
        },
    }
}

async fn handle(
    state: AppState,
    identity: Arc<Identity>,
    mut request: Request,
    next: Next,
) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let types = state.registry.types();
    let (kind, start) = (kind_of(&types, &method, request.uri()), Instant::now());
    let telemetry = state.telemetry.clone();
    let is_public = PUBLIC_PATHS.contains(&&*path);
    let audit = state.audit.as_ref().filter(|_| !is_public);
    let notes = Notes::new(audit.is_some());
    let entry = audit.map(|audit| audit.begin(&types, &request, notes.clone()));
    request.extensions_mut().insert(notes.clone());
    // These last as long as the client wants.
    let is_long = kind.verb == "WATCH" || LONG.contains(&kind.subresource);
    let count = |response: &Response| {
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
    let has_certificate = !identity.is_anonymous();
    // A client certificate takes precedence over a token.
    let mut identity = match bearer_token(&request) {
        Some(token) if identity.is_anonymous() => match identify(&state, token).await {
            Ok(Some(identity)) => Arc::new(identity),
            Ok(None) => {
                debug!(%method, path, "invalid token");
                let response = unauthorized();
                count(&response);
                if let Some(entry) = entry {
                    entry.finish(None, None, &response, false);
                }
                return response;
            }
            Err(error) => return error.into_response(),
        },
        _ => identity,
    };
    let sender = identity.clone();
    let allowed = if has_certificate && is_foreign(&request) {
        let message = "a page of another site cannot use the client certificate of a browser";
        Err(ApiError::new(403, "Forbidden", message))
    } else {
        let (uri, headers) = (request.uri().clone(), request.headers());
        check(&state, identity.clone(), &method, uri, headers).await
    };
    let mut response = match allowed {
        Ok(user) => {
            identity = user.clone();
            request.extensions_mut().insert(user);
            next.run(request).await
        }
        Err(error) => error.into_response(),
    };
    for warning in notes.take_warnings() {
        resources::warn(&mut response, &warning);
    }
    // Otherwise, kubectl decides with the clock whether its copies are new enough.
    let headers = response.headers_mut();
    headers
        .entry(CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-cache, private"));
    count(&response);
    if let Some(entry) = entry {
        let impersonated = (!Arc::ptr_eq(&sender, &identity)).then_some(&*identity);
        entry.finish(Some(&sender), impersonated, &response, is_long);
    }
    debug!(
        user = identity.user,
        %method,
        path,
        status = response.status().as_u16(),
        "request"
    );
    response
}

/// Whether a browser sends this for a page of another site, and it does more than read. Browsers add
/// client certificates to such requests without asking.
fn is_foreign(request: &Request) -> bool {
    let headers = request.headers();
    let site = headers.get("sec-fetch-site").map(HeaderValue::as_bytes);
    let reads = [Method::GET, Method::HEAD, Method::OPTIONS].contains(request.method())
        && !headers.contains_key(UPGRADE);
    !reads
        && match site {
            Some(site) => [&b"cross-site"[..], b"same-site"].contains(&site),
            // Some browsers leave it out for WebSockets.
            None => has_foreign_origin(request),
        }
}

/// Whether a browser sends this, and the header `Origin` names another server. Libraries for
/// WebSockets also send any origin, but only browsers call themselves Mozilla, which pages cannot
/// change for a WebSocket. `kubectl proxy` passes on what browsers send for the pages that it serves,
/// and adds `X-Forwarded-For`, which pages cannot do either.
fn has_foreign_origin(request: &Request) -> bool {
    let headers = request.headers();
    let Some(origin) = headers.get(ORIGIN) else {
        return false;
    };
    let agent = headers.get(USER_AGENT).map(HeaderValue::as_bytes);
    let is_browser = agent.is_some_and(|agent| agent.starts_with(b"Mozilla/"));
    if !is_browser || headers.contains_key("x-forwarded-for") {
        return false;
    }
    let host = headers.get(HOST).and_then(|host| host.to_str().ok());
    let host = host.or_else(|| request.uri().authority().map(|name| name.as_str()));
    let origin = origin.to_str().ok();
    let origin = origin.and_then(|origin| origin.strip_prefix("https://"));
    let short = |name: &str| {
        let name = name.to_ascii_lowercase();
        name.strip_suffix(":443").map(str::to_owned).unwrap_or(name)
    };
    origin.is_none() || origin.map(short) != host.map(short)
}

/// Subresources whose requests can take any time.
const LONG: [&str; 5] = ["attach", "exec", "log", "portforward", "proxy"];
/// Subresources that run something, or reach it, even with GET.
const SESSIONS: [&str; 3] = ["attach", "exec", "portforward"];
const SUBRESOURCES: [&str; 8] = [
    "approval",
    "binding",
    "ephemeralcontainers",
    "eviction",
    "resize",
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
        kind.group = types.group(group).unwrap_or_default();
        // For reviews and usage as well, which are not in the list of types.
        kind.version = Resource::version_of(kind.group);
        if let Some(remote) = aggregation::remote(types, uri.path()) {
            // The server does not know which types exist there.
            kind.version = remote.version;
        } else if let Some(found) = resources::shown(types, uri.path()) {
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
        "gitVersion": format!("v{KUBERNETES_VERSION}+kubelik-{VERSION}"),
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
        // For the audit log.
        let failure = Extension(Failure::from(&self));
        (code, retry, failure, Json(self.to_status())).into_response()
    }
}
