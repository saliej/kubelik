//! Requests for groups that a server in a Pod answers for (API aggregation).
//!
//! This server checks who sends a request and whether it is allowed, and passes it on together with
//! the name of the user. The other server trusts that name because of the client certificate.

use std::collections::HashMap;
use std::error::Error as StdError;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Query, Request, State};
use axum::http::header::{ACCEPT, AUTHORIZATION, HOST, LOCATION, UPGRADE, USER_AGENT};
use axum::http::uri::Uri;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use futures_util::future::{join_all, select_ok};
use http_body_util::{BodyExt, Limited};
use hyper::client::conn::http1::SendRequest;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use tokio_rustls::rustls::pki_types::ServerName;
use tracing::{debug, warn};

use super::http::{AppState, blocking};
use super::webhook::{Failure, tls};
use super::{Certificates, proxy};
use crate::agent::Access;
use crate::api::aggregation::Remote;
use crate::api::document::{at, items, name, now_timestamp, text};
use crate::api::{
    API_SERVICES, ApiError, ENDPOINTS, FieldValidation, Filter, Part, PatchType, Registry,
    SERVICES, Scope, Types,
};
use crate::auth::Identity;
use crate::auth::access::{Action, MASTERS, Target};
use crate::controllers::{changed_since, condition};
use crate::datastore::Revision;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a server may take to say what it has.
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// How often this is asked even if nothing changes, and after a failure.
const INTERVAL: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(5);
/// How many questions have to fail.
const ATTEMPTS: usize = 5;
/// How long a server may take to begin an answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
/// The shortest time between two checks. Many changes can come at once.
const PAUSE: Duration = Duration::from_secs(1);
/// The largest description that is read.
const MAX_ANSWER: usize = 4 * 1024 * 1024;
const OPENAPI: &str = "/openapi/v3";

/// What a server said when it was asked last.
struct Known {
    remote: Remote,
    /// The entries of the discovery document.
    resources: Vec<Value>,
    /// Where the description of the types is, if there is one.
    openapi: Option<String>,
    /// Whether the last question was successful.
    is_fresh: bool,
}

/// Reaches the servers that extend the API.
pub(super) struct Aggregator {
    pub registry: Arc<Registry>,
    /// Missing if this server does not run Pods.
    pub access: Option<Access>,
    pub certificates: watch::Receiver<Certificates>,
    known: RwLock<HashMap<String, Known>>,
}

impl Aggregator {
    pub(super) fn new(
        registry: Arc<Registry>,
        access: Option<Access>,
        certificates: watch::Receiver<Certificates>,
    ) -> Self {
        Self {
            registry,
            access,
            certificates,
            known: RwLock::default(),
        }
    }

    fn with_known<T>(&self, remote: &Remote, read: impl FnOnce(&Known) -> T) -> Option<T> {
        let known = self.known.read().unwrap_or_else(PoisonError::into_inner);
        let known = known.get(&remote.name);
        known.filter(|known| known.remote == *remote).map(read)
    }

    /// The types of a server, and whether they are up to date.
    pub(super) fn resources(&self, remote: &Remote) -> (Vec<Value>, bool) {
        self.with_known(remote, |known| (known.resources.clone(), known.is_fresh))
            .unwrap_or_default()
    }

    /// Where the description of the types is, relative to this server.
    pub(super) fn openapi(&self, remote: &Remote) -> Option<String> {
        self.with_known(remote, |known| known.openapi.clone())?
    }

    /// Open a connection for one request.
    async fn connect(&self, remote: &Remote) -> Result<SendRequest<Body>, Failure> {
        let access = self
            .access
            .as_ref()
            .ok_or("this server does not run pods")?;
        let (registry, wanted) = (self.registry.clone(), remote.clone());
        let address = blocking(move || {
            proxy::find_server(&registry, &wanted.namespace, &wanted.service, wanted.port)
        });
        let address = address.await.map_err(|error| error.message)?;
        let front = self.certificates.borrow().front.clone();
        let tls = tls(&remote.bundle, remote.is_insecure, Some(&front.client))?;
        let name = ServerName::try_from(host(remote))?;
        let connection = async {
            let connection = access.reach(address, false).await?;
            tls.connect(name, connection).await
        };
        let connection = timeout(CONNECT_TIMEOUT, connection).await??;
        Ok(proxy::handshake(connection).await?)
    }

    /// Ask a server something for this one.
    pub(super) async fn ask(&self, remote: &Remote, path: &str) -> Result<Value, Failure> {
        let work = async {
            let mut sender = self.connect(remote).await?;
            let mut request = Request::get(path)
                .header(HOST, authority(remote))
                .header(ACCEPT, "application/json")
                .header(USER_AGENT, "kube-aggregator")
                .body(Body::empty())?;
            let user = Identity::new(
                "system:kube-aggregator".to_owned(),
                vec![MASTERS.to_owned()],
            );
            introduce(request.headers_mut(), &user)?;
            let response = sender.send_request(request).await?;
            let status = response.status();
            if !status.is_success() {
                return Err(format!("bad status: {}", status.as_u16()).into());
            }
            let body = Limited::new(response.into_body(), MAX_ANSWER);
            Ok(serde_json::from_slice(&body.collect().await?.to_bytes())?)
        };
        match timeout(CHECK_TIMEOUT, work).await {
            Ok(result) => result,
            Err(_) => Err("the server does not answer".into()),
        }
    }

    /// Find out whether a server works and what it has. Returns whether it works.
    async fn check(&self, remote: &Remote) -> bool {
        let (registry, wanted) = (self.registry.clone(), remote.clone());
        let mut problem = match blocking(move || find_problem(&registry, &wanted)).await {
            Ok(problem) => problem,
            Err(error) => Some(("ServiceAccessError", error.message)),
        };
        let mut found = None;
        if problem.is_none() {
            let path = remote.path();
            let mut answer = self.ask(remote, &path).await;
            if answer.is_err() {
                // One of its Pods can fail while the others work. Each question goes to any of them.
                let more = (1..ATTEMPTS).map(|_| Box::pin(self.ask(remote, &path)));
                answer = select_ok(more).await.map(|(answer, _)| answer);
            }
            match answer {
                Ok(answer) => {
                    let openapi = self.ask(remote, OPENAPI).await.ok();
                    let openapi = openapi.and_then(|index| openapi_path(&index, &path));
                    found = Some((items(&answer["resources"]).to_vec(), openapi));
                }
                Err(error) => {
                    let url = format!("https://{}{path}", authority(remote));
                    let message = format!("failing or missing response from {url}: {error}");
                    problem = Some(("FailedDiscoveryCheck", message));
                }
            }
        }
        {
            let mut known = self.known.write().unwrap_or_else(PoisonError::into_inner);
            let last = known.remove(&remote.name);
            let last = last.filter(|last| last.remote == *remote);
            let is_fresh = found.is_some();
            // What was there before is better than nothing.
            let last = last.map(|last| (last.resources, last.openapi));
            let (resources, openapi) = found.or(last).unwrap_or_default();
            let new = Known {
                remote: remote.clone(),
                resources,
                openapi,
                is_fresh,
            };
            known.insert(remote.name.clone(), new);
        }
        let works = problem.is_none();
        let (registry, remote) = (self.registry.clone(), remote.clone());
        let written = blocking(move || report(&registry, &remote, problem)).await;
        if let Err(error) = written
            && ![404, 409].contains(&error.code)
        {
            warn!("cannot write the state of an APIService: {}", error.message);
        }
        works
    }

    /// Look at all servers whenever something changes, and regularly.
    pub(super) async fn run(self: Arc<Self>) {
        let mut revisions = self.registry.store().revisions();
        loop {
            let position = *revisions.borrow_and_update();
            let registry = self.registry.clone();
            let remotes = match blocking(move || registered(&registry)).await {
                Ok((remotes, _)) => remotes,
                Err(error) => {
                    warn!("cannot read the APIServices: {}", error.message);
                    sleep(RETRY).await;
                    continue;
                }
            };
            {
                let mut known = self.known.write().unwrap_or_else(PoisonError::into_inner);
                known.retain(|name, _| remotes.iter().any(|remote| remote.name == *name));
            }
            let results = join_all(remotes.iter().map(|remote| self.check(remote))).await;
            sleep(PAUSE).await;
            let timer = async {
                match (results.is_empty(), results.contains(&false)) {
                    (true, _) => std::future::pending().await,
                    (false, true) => sleep(RETRY).await,
                    (false, false) => sleep(INTERVAL).await,
                }
            };
            tokio::select! {
                () = timer => {}
                () = self.changed(&mut revisions, position, &remotes) => {}
            }
        }
    }

    /// Wait until something changes that matters.
    async fn changed(
        &self,
        revisions: &mut watch::Receiver<Revision>,
        mut position: Revision,
        remotes: &[Remote],
    ) {
        loop {
            let (registry, remotes) = (self.registry.clone(), remotes.to_vec());
            let check = move || {
                let (is_relevant, current) = changed_since(&registry, &[&API_SERVICES], position)?;
                if is_relevant {
                    // The checks change these objects themselves, which is not a reason for another.
                    let (new, are_known) = registered(&registry)?;
                    if new != remotes || !are_known {
                        return Ok((true, current));
                    }
                }
                if remotes.is_empty() {
                    return Ok((false, current));
                }
                let (is_relevant, checked) =
                    changed_since(&registry, &[&SERVICES, &ENDPOINTS], position)?;
                Ok((is_relevant, current.min(checked)))
            };
            match blocking(check).await {
                Ok((false, current)) => position = current,
                _ => return,
            }
            if revisions.changed().await.is_err() {
                std::future::pending().await
            }
        }
    }
}

/// The servers that are registered, and whether the state of all of them is known.
fn registered(registry: &Registry) -> Result<(Vec<Remote>, bool), ApiError> {
    let scope = Scope {
        resource: &API_SERVICES,
        namespace: None,
    };
    let entries = registry.list(&scope, &Filter::default())?.0;
    let remotes = Remote::all(&entries);
    let is_known = |remote: &Remote| {
        let mut entries = entries.iter();
        entries
            .find(|entry| name(entry) == remote.name)
            .is_some_and(|entry| condition(entry, "Available").is_some())
    };
    let are_known = remotes.iter().all(is_known);
    Ok((remotes, are_known))
}

fn host(remote: &Remote) -> String {
    format!("{}.{}.svc", remote.service, remote.namespace)
}

fn authority(remote: &Remote) -> String {
    format!("{}:{}", host(remote), remote.port)
}

/// Where the index says that the description of a version is.
fn openapi_path(index: &Value, path: &str) -> Option<String> {
    let entry = &index["paths"][path.trim_start_matches('/')]["serverRelativeURL"];
    let expected = format!("{OPENAPI}{path}");
    let is_own = |url: &&str| url.split('?').next() == Some(&expected);
    entry.as_str().filter(is_own).map(str::to_owned)
}

/// Why a server cannot be reached, as far as this is known without asking it.
fn find_problem(
    registry: &Registry,
    remote: &Remote,
) -> Result<Option<(&'static str, String)>, ApiError> {
    let find = |resource| {
        let scope = Scope {
            resource,
            namespace: Some(remote.namespace.clone()),
        };
        match registry.get(&scope, &remote.service) {
            Ok(object) => Ok(Some(object)),
            Err(error) if error.code == 404 => Ok(None),
            Err(error) => Err(error),
        }
    };
    let (service, namespace) = (&remote.service, &remote.namespace);
    let Some(object) = find(&SERVICES)? else {
        let message = format!("service/{service} in {namespace:?} is not present");
        return Ok(Some(("ServiceNotFound", message)));
    };
    let mut ports = items(at(&object, &["spec", "ports"])).iter();
    let Some(port) = ports.find(|port| port["port"] == remote.port) else {
        let port = remote.port;
        let message = format!("service/{service} in {namespace:?} is not listening on port {port}");
        return Ok(Some(("ServicePortError", message)));
    };
    let Some(endpoints) = find(&ENDPOINTS)? else {
        let message = format!("cannot find endpoints for service/{service} in {namespace:?}");
        return Ok(Some(("EndpointsNotFound", message)));
    };
    let port = text(port, &["name"]);
    let has_address = items(&endpoints["subsets"]).iter().any(|subset| {
        let mut ports = items(&subset["ports"]).iter();
        !items(&subset["addresses"]).is_empty()
            && ports.any(|candidate| text(candidate, &["name"]) == port)
    });
    if has_address {
        return Ok(None);
    }
    let message = format!(
        "endpoints for service/{service} in {namespace:?} have no addresses with port name {port:?}"
    );
    Ok(Some(("MissingEndpoints", message)))
}

/// Write the condition `Available` if it is different.
fn report(
    registry: &Registry,
    remote: &Remote,
    problem: Option<(&'static str, String)>,
) -> Result<(), ApiError> {
    let scope = Scope {
        resource: &API_SERVICES,
        namespace: None,
    };
    let entry = registry.get(&scope, &remote.name)?;
    let (status, (reason, message)) = match problem {
        None => ("True", ("Passed", "all checks passed".to_owned())),
        Some(problem) => ("False", problem),
    };
    let mut new = json!({
        "type": "Available",
        "status": status,
        "lastTransitionTime": now_timestamp(),
        "reason": reason,
        "message": message,
    });
    let mut conditions = items(at(&entry, &["status", "conditions"])).to_vec();
    match conditions.iter_mut().find(|old| old["type"] == "Available") {
        Some(old) => {
            if old["status"] == status {
                new["lastTransitionTime"] = old["lastTransitionTime"].clone();
            }
            if *old == new {
                return Ok(());
            }
            *old = new;
        }
        None => conditions.push(new),
    }
    let patch = json!({
        "metadata": {
            "uid": entry["metadata"]["uid"],
            "resourceVersion": entry["metadata"]["resourceVersion"],
        },
        "status": {"conditions": conditions},
    });
    let (name, part) = (name(&entry), Part::Status);
    let validation = FieldValidation::Ignore;
    registry
        .patch(&scope, name, part, PatchType::Merge, &patch, validation)
        .map(drop)
}

/// The parts of a path in a group that another server answers for.
struct Route<'a> {
    remote: &'a Remote,
    /// Empty for the version itself.
    segments: Vec<String>,
}

/// Who has to answer a request. `None` if it is this server. Paths whose meaning is not clear are
/// refused, because the other server could understand them in another way than the check of the
/// permissions.
fn find<'a>(types: &'a Types, path: &str) -> Option<Result<Route<'a>, ApiError>> {
    let rest = path.strip_prefix("/apis/")?;
    let (group, rest) = rest.split_once('/')?;
    let (version, rest) = rest.split_once('/').unwrap_or((rest, ""));
    let remote = types.remote(group, version)?;
    if rest.is_empty() {
        let segments = Vec::new();
        return Some(Ok(Route { remote, segments }));
    }
    let segments: Option<Vec<_>> = rest.split('/').map(decode).collect();
    // Upstream still knows old forms of requests that begin like this.
    let segments = segments.filter(|all| !["proxy", "watch"].contains(&&*all[0]));
    let route = segments.map(|segments| Route { remote, segments });
    Some(route.ok_or_else(ApiError::unknown_path))
}

/// Read one part of a path. `None` if it is not clear.
fn decode(segment: &str) -> Option<String> {
    let mut bytes = segment.bytes();
    let mut decoded = Vec::with_capacity(segment.len());
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            decoded.push(byte);
            continue;
        }
        let mut digit = || char::from(bytes.next()?).to_digit(16);
        let (high, low) = (digit()?, digit()?);
        decoded.push(u8::try_from(high * 16 + low).ok()?);
    }
    let decoded = String::from_utf8(decoded).ok()?;
    let is_clear = !["", ".", ".."].contains(&&*decoded)
        && !decoded.contains(['/', '%', '\\'])
        && !decoded.chars().any(char::is_control);
    is_clear.then_some(decoded)
}

/// The server that answers for a path, if it is not this one.
pub(super) fn remote<'a>(types: &'a Types, path: &str) -> Option<&'a Remote> {
    find(types, path)?.ok().map(|route| route.remote)
}

/// What a request for another server does, as far as permissions are concerned.
pub(super) fn action(types: &Types, method: &Method, uri: &Uri) -> Option<Action> {
    let route = find(types, uri.path())?;
    let lower = method.as_str().to_ascii_lowercase();
    let parameters = Query::<Vec<(String, String)>>::try_from_uri(uri);
    let parameters = parameters.map(|Query(all)| all).unwrap_or_default();
    let Some(route) = route.ok().filter(|route| !route.segments.is_empty()) else {
        return Some(Action {
            verb: lower,
            target: Target::Path(uri.path().to_owned()),
        });
    };
    let all: Vec<_> = route.segments.iter().map(String::as_str).collect();
    let (namespace, rest) = match all.as_slice() {
        // These belong to the namespace itself.
        ["namespaces", namespace] | ["namespaces", namespace, "status" | "finalize", ..] => {
            (*namespace, &all[..])
        }
        ["namespaces", namespace, rest @ ..] => (*namespace, rest),
        rest => ("", rest),
    };
    let mut parts = rest.iter().copied();
    let resource = parts.next().unwrap_or_default();
    let mut name = parts.next().unwrap_or_default().to_owned();
    let subresource = parts.next();
    let verb = match lower.as_str() {
        "get" | "head" if !name.is_empty() => "get",
        "get" | "head" => {
            let values = |key: &str| {
                let values = parameters.iter().filter(move |(name, _)| name == key);
                values
                    .map(|(_, value)| value.clone())
                    .collect::<Vec<String>>()
            };
            // A role can allow to list only one object.
            if let [selector] = values("fieldSelector").as_slice()
                && let Some(wanted) = selector.strip_prefix("metadata.name=")
                && !wanted.contains([',', '=', '\\'])
            {
                wanted.clone_into(&mut name);
            }
            // The other server only looks at the first value.
            let watch = values("watch")
                .first()
                .map(|value| value.to_ascii_lowercase());
            if watch.is_some_and(|value| !["false", "0"].contains(&value.as_str())) {
                "watch"
            } else {
                "list"
            }
        }
        "post" => "create",
        "put" => "update",
        "delete" if name.is_empty() => "deletecollection",
        other => other,
    };
    Some(Action {
        verb: verb.to_owned(),
        target: Target::Resource {
            group: route.remote.group.to_owned(),
            resource: subresource.map_or(resource.to_owned(), |name| format!("{resource}/{name}")),
            namespace: namespace.to_owned(),
            name,
        },
    })
}

/// Pass requests on that another server has to answer. Runs after the check of the permissions.
pub(super) async fn route(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let types = state.registry.types();
    let path = request.uri().path();
    // The descriptions of types are at paths of their own.
    let path = path.strip_prefix(OPENAPI).unwrap_or(path);
    let remote = match find(&types, path) {
        None => return next.run(request).await,
        Some(Err(error)) => return error.into_response(),
        Some(Ok(route)) => route.remote,
    };
    let is_watch = action(&types, request.method(), request.uri())
        .is_some_and(|action| action.verb == "watch");
    match respond(&state, remote, request, is_watch).await {
        Ok(response) if is_watch => {
            // Otherwise the server could not stop while somebody waits for changes.
            let mut stopping = state.stopping.clone();
            let stopped = async move {
                let _ = stopping.wait_for(|stopping| *stopping).await;
            };
            let end = |body: Body| {
                let stopped = Box::pin(stopped);
                Body::from_stream(body.into_data_stream().take_until(stopped))
            };
            response.map(end)
        }
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn respond(
    state: &AppState,
    remote: &Remote,
    mut request: Request,
    is_watch: bool,
) -> Result<Response, ApiError> {
    // A session of `kubectl exec`, for example, can begin late.
    let is_limited = !is_watch && !request.headers().contains_key(UPGRADE);
    // The middleware always sets it. Without it, nobody has any permissions.
    let user = request.extensions().get::<Arc<Identity>>().cloned();
    let user = user.unwrap_or_else(|| Arc::new(Identity::anonymous()));
    let path = request.uri().path_and_query();
    let path = path.map_or("/", |path| path.as_str()).to_owned();
    let mut forwarded = proxy::copy(&mut request, &path)?;
    let headers = forwarded.headers_mut();
    let host = HeaderValue::from_str(&authority(remote));
    headers.insert(HOST, host.map_err(|error| ApiError::internal(&error))?);
    introduce(headers, &user)
        .map_err(|error| ApiError::bad_request(format!("the user cannot be passed on: {error}")))?;
    let failed = |error: &dyn StdError| {
        debug!("cannot reach {}: {error}", remote.name);
        let message = format!("error trying to reach service: {error}");
        ApiError::new(503, "ServiceUnavailable", message)
    };
    let sender = state.aggregator.connect(remote).await;
    let mut sender = sender.map_err(|error| failed(&*error))?;
    let exchange = proxy::exchange(&mut sender, forwarded, &mut request);
    let response = if is_limited {
        let late = |_| {
            let message = "the server for this group does not answer";
            ApiError::new(504, "Timeout", message)
        };
        timeout(ANSWER_TIMEOUT, exchange).await.map_err(late)?
    } else {
        exchange.await
    };
    let response = response.map_err(|error| failed(&error))?;
    if response.status().is_redirection() && response.headers().contains_key(LOCATION) {
        // Clients would send their credentials there.
        let message = "the server for this group attempted to redirect the request";
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY.as_u16(),
            "BadGateway",
            message,
        ));
    }
    Ok(response)
}

/// Say for whom a request is. Whatever the client itself says about this has to disappear.
fn introduce(headers: &mut HeaderMap, user: &Identity) -> Result<(), Failure> {
    let claims: Vec<_> = headers
        .keys()
        .filter(|name| name.as_str().starts_with("x-remote-"))
        .cloned()
        .collect();
    for name in claims {
        headers.remove(name);
    }
    debug_assert!(!headers.contains_key(AUTHORIZATION));
    let value = |text: &str| HeaderValue::from_bytes(text.as_bytes());
    headers.insert("x-remote-user", value(&user.user)?);
    if !user.uid.is_empty() {
        headers.insert("x-remote-uid", value(&user.uid)?);
    }
    for group in &user.groups {
        headers.append("x-remote-group", value(group)?);
    }
    for (key, values) in user.extra.as_object().into_iter().flatten() {
        let name: HeaderName = format!("x-remote-extra-{}", escape(key)).parse()?;
        for entry in items(values).iter().filter_map(Value::as_str) {
            headers.append(&name, value(entry)?);
        }
    }
    Ok(())
}

/// Write a key as a part of the name of a header.
fn escape(key: &str) -> String {
    let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || b"!#$&'*+-.^_`|~".contains(&byte);
    key.bytes()
        .map(|byte| {
            if is_plain(byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types() -> Types {
        let entry = |group: &str, version: &str| {
            json!({
                "metadata": {"name": format!("{version}.{group}")},
                "spec": {
                    "group": group,
                    "version": version,
                    "groupPriorityMinimum": 100,
                    "versionPriority": 10,
                    "service": {"namespace": "a", "name": "b", "port": 443},
                },
            })
        };
        let groups = [
            entry("example.org", "v1"),
            entry("apps", "v1"),
            entry("metrics.k8s.io", "v1beta1"),
        ];
        Types::with_remotes(&groups)
    }

    #[test]
    fn requests_need_the_permissions_that_the_other_server_sees() {
        let types = types();
        let base = "/apis/example.org/v1";
        for (method, path, expected) in [
            ("GET", "/namespaces/a/widgets", ["list", "widgets", "a", ""]),
            (
                "GET",
                "/namespaces/a/widgets?watch=1",
                ["watch", "widgets", "a", ""],
            ),
            // Only the first value counts, and the case does not.
            (
                "GET",
                "/widgets?watch=False&watch=1",
                ["list", "widgets", "", ""],
            ),
            (
                "GET",
                "/widgets?watch=yes&fieldSelector=metadata.name%3Db",
                ["watch", "widgets", "", "b"],
            ),
            (
                "GET",
                "/namespaces/a/pods/%2A/requests",
                ["get", "pods/requests", "a", "*"],
            ),
            (
                "GET",
                "/namespaces/a/widgets/b%63",
                ["get", "widgets", "a", "bc"],
            ),
            (
                "DELETE",
                "/namespaces/a/widgets",
                ["deletecollection", "widgets", "a", ""],
            ),
            (
                "PUT",
                "/widgets/b/status",
                ["update", "widgets/status", "", "b"],
            ),
            ("GET", "/namespaces/a", ["get", "namespaces", "a", "a"]),
            (
                "PUT",
                "/namespaces/a/status",
                ["update", "namespaces/status", "a", "a"],
            ),
        ] {
            let uri: Uri = format!("{base}{path}").parse().expect("URI");
            let method: Method = method.parse().expect("method");
            let action = action(&types, &method, &uri).expect("another server");
            let Target::Resource {
                group,
                resource,
                namespace,
                name,
            } = &action.target
            else {
                panic!("{path}: {action:?}");
            };
            assert_eq!(group, "example.org");
            assert_eq!(
                [&action.verb, resource, namespace, name],
                expected,
                "{path}"
            );
        }
    }

    #[test]
    fn unclear_paths_are_refused() {
        let types = types();
        for path in [
            "/namespaces/a%2Fb/widgets",
            "/namespaces/../widgets",
            "/namespaces/a/%2e%2E/widgets",
            "/namespaces//widgets",
            "/widgets/a%252Fb",
            "/widgets/a%0A",
            "/widgets/%zz",
            "/widgets/%FF",
            "/widgets/",
            "/watch/widgets",
            "/proxy/widgets",
        ] {
            let path = format!("/apis/example.org/v1{path}");
            assert!(find(&types, &path).expect("found").is_err(), "{path}");
            let action = action(&types, &Method::GET, &path.parse().expect("URI"));
            let target = action.expect("another server").target;
            assert!(matches!(target, Target::Path(_)), "{path}");
        }
    }

    #[test]
    fn only_the_usage_can_move_to_another_server() {
        let types = types();
        for (path, expected) in [
            ("/apis/example.org/v1", true),
            ("/apis/example.org/v1/", true),
            ("/apis/metrics.k8s.io/v1beta1/pods", true),
            ("/apis/example.org/v2/widgets", false),
            ("/apis/example.org", false),
            ("/apis/apps/v1/deployments", false),
            ("/api/v1/pods", false),
        ] {
            assert_eq!(remote(&types, path).is_some(), expected, "{path}");
        }
    }

    #[test]
    fn clients_cannot_choose_who_they_are() {
        let mut user = Identity::new("jane".to_owned(), vec!["a".to_owned(), "b".to_owned()]);
        user.extra = json!({"example.org/Key": ["1", "2"]});
        let mut headers = HeaderMap::new();
        for name in ["X-Remote-User", "x-remote-uid", "X-Remote-Extra-Scopes"] {
            let name: HeaderName = name.parse().expect("name");
            headers.append(name, HeaderValue::from_static("admin"));
        }
        headers.append("x-remote-group", HeaderValue::from_static("system:masters"));
        introduce(&mut headers, &user).expect("introduce");
        let mut all: Vec<_> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.to_str().expect("text")))
            .collect();
        all.sort_unstable();
        assert_eq!(
            all,
            [
                ("x-remote-extra-example.org%2fkey", "1"),
                ("x-remote-extra-example.org%2fkey", "2"),
                ("x-remote-group", "a"),
                ("x-remote-group", "b"),
                ("x-remote-user", "jane"),
            ]
        );
        user.user = "a\nx-remote-group: system:masters".to_owned();
        assert!(introduce(&mut headers, &user).is_err());
    }
}
