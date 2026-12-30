//! Requests that are passed on to a server in a Pod, or to one that a Service selects.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{
    ACCEPT_ENCODING, AUTHORIZATION, CONNECTION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE,
    HOST, LOCATION, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION, TE, TRAILER, TRANSFER_ENCODING,
    UPGRADE,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use futures_util::stream::unfold;
use hyper::client::conn::http1::{self, SendRequest};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::time::timeout;
use tracing::debug;

use super::http::{AppState, blocking};
use super::links::Rewriter;
use super::resources::client;
use super::streams::splice;
use crate::agent::Connection;
use crate::api::document::{at, items, text};
use crate::api::{ApiError, ENDPOINTS, PODS, Registry, SERVICES, Scope};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Headers that only apply to one connection.
const CONNECTION_HEADERS: [HeaderName; 8] = [
    CONNECTION,
    PROXY_AUTHENTICATE,
    PROXY_AUTHORIZATION,
    TE,
    TRAILER,
    TRANSFER_ENCODING,
    UPGRADE,
    HeaderName::from_static("keep-alive"),
];

/// Which server a client wants to reach: `NAME`, `NAME:PORT`, or `SCHEME:NAME:PORT`.
#[derive(Debug, PartialEq, Eq)]
struct Target<'a> {
    tls: bool,
    name: &'a str,
    /// Empty for the first port of the Pod.
    port: &'a str,
}

impl<'a> Target<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let parts: Vec<_> = text.split(':').collect();
        let (scheme, name, port) = match parts.as_slice() {
            [name] => ("", *name, ""),
            [name, port] => ("", *name, *port),
            [scheme, name, port] => (*scheme, *name, *port),
            _ => return None,
        };
        let tls = match scheme {
            "" | "http" => false,
            "https" => true,
            _ => return None,
        };
        (!name.is_empty()).then_some(Self { tls, name, port })
    }

    /// The address of a server in a Pod.
    fn address(&self, pod: &Value) -> Result<SocketAddr, ApiError> {
        let port = if self.port.is_empty() {
            items(at(pod, &["spec", "containers"]))
                .iter()
                .find_map(|container| items(&container["ports"]).first())
                .map_or(Some(if self.tls { 443 } else { 80 }), |port| {
                    u16::try_from(port["containerPort"].as_u64()?).ok()
                })
        } else {
            self.port.parse().ok()
        };
        let port = port
            .filter(|port| *port > 0)
            .ok_or_else(|| ApiError::bad_request(format!("{:?} is not a valid port", self.port)))?;
        let address: IpAddr = text(pod, &["status", "podIP"]).parse().map_err(|_| {
            ApiError::bad_request(format!("pod {:?} has no address yet", self.name))
        })?;
        if !is_allowed(address) {
            return Err(ApiError::bad_request("address not allowed"));
        }
        Ok(SocketAddr::new(address, port))
    }
}

/// Find a server for the port of a Service.
pub(super) fn find_server(
    registry: &Registry,
    namespace: &str,
    name: &str,
    port: u16,
) -> Result<SocketAddr, ApiError> {
    let scope = Scope {
        resource: &SERVICES,
        namespace: Some(namespace.to_owned()),
    };
    let port = port.to_string();
    let target = Target {
        tls: true,
        name,
        port: &port,
    };
    choose(registry, &scope, &target)
}

/// Find a ready Pod of a Service, and return its address.
fn choose(registry: &Registry, scope: &Scope, target: &Target) -> Result<SocketAddr, ApiError> {
    let name = target.name;
    let unavailable = |message: String| ApiError::new(503, "ServiceUnavailable", message);
    let service = registry.get(scope, name)?;
    // Clients can use the number of a port instead of its name.
    let ports = items(at(&service, &["spec", "ports"]));
    let port_name = match target.port.parse::<u16>() {
        Ok(number) => ports
            .iter()
            .find(|port| port["port"] == number)
            .map(|port| text(port, &["name"]))
            .ok_or_else(|| {
                unavailable(format!(
                    "no service port {number} found for service {name:?}"
                ))
            })?,
        Err(_) => target.port,
    };
    let find = |resource, name: &str| {
        let scope = Scope {
            resource,
            namespace: scope.namespace.clone(),
        };
        match registry.get(&scope, name) {
            Err(error) if error.code == 404 => Ok(Value::Null),
            other => other,
        }
    };
    let endpoints = find(&ENDPOINTS, name)?;
    let mut found = Vec::new();
    for subset in items(&endpoints["subsets"]) {
        let ports = items(&subset["ports"]).iter();
        let mut ports = ports.filter(|port| text(port, &["name"]) == port_name);
        let Some(port) = ports.next().and_then(|port| port["port"].as_u64()) else {
            continue;
        };
        let Ok(port) = u16::try_from(port) else {
            continue;
        };
        for address in items(&subset["addresses"]) {
            found.push((address, port));
        }
    }
    let start = OffsetDateTime::now_utc().nanosecond() as usize;
    for index in 0..found.len() {
        let (entry, port) = found[(start + index) % found.len()];
        let reference = &entry["targetRef"];
        let ip = text(entry, &["ip"]);
        // Users can write endpoints. They must not lead to anything but Pods.
        if reference["kind"] != "Pod"
            || text(
                &find(&PODS, text(reference, &["name"]))?,
                &["status", "podIP"],
            ) != ip
        {
            continue;
        }
        if let Some(ip) = ip.parse().ok().filter(|ip| is_allowed(*ip)) {
            return Ok(SocketAddr::new(ip, port));
        }
    }
    Err(unavailable(format!(
        "no endpoints available for service {name:?}"
    )))
}

/// The status of a Pod must not give access to services that only the host should reach.
fn is_allowed(address: IpAddr) -> bool {
    let is_local = match address.to_canonical() {
        IpAddr::V4(address) => address.is_link_local() || address.is_broadcast(),
        IpAddr::V6(address) => address.is_unicast_link_local(),
    };
    let address = address.to_canonical();
    !(is_local || address.is_loopback() || address.is_unspecified() || address.is_multicast())
}

/// Pass a request on. `rest` is the path after `proxy/`.
pub(super) async fn respond(
    state: AppState,
    scope: Scope,
    name: String,
    rest: Option<String>,
    mut request: Request,
) -> Result<Response, ApiError> {
    let registry = client(&state, &request);
    let route = rest.clone().unwrap_or_default();
    let (address, tls) = blocking(move || {
        let kind = scope.resource.singular;
        let target = Target::parse(&name)
            .ok_or_else(|| ApiError::bad_request(format!("invalid {kind} request {name:?}")))?;
        let options = json!({
            "apiVersion": "v1",
            "kind": format!("{}ProxyOptions", scope.resource.kind),
            "path": route,
        });
        registry.admit("CONNECT", &scope, target.name, "proxy", options)?;
        let address = if scope.resource.is(&SERVICES) {
            choose(&registry, &scope, &target)?
        } else {
            target.address(&registry.get(&scope, target.name)?)?
        };
        Ok((address, target.tls))
    })
    .await?;
    let access = state
        .access
        .clone()
        .ok_or_else(|| ApiError::new(503, "ServiceUnavailable", "this server does not run pods"))?;

    let is_upgrade = request.headers().contains_key(UPGRADE);
    let own_path = request.uri().path().to_owned();
    let query = request.uri().query();
    let query = query.map_or_else(String::new, |query| format!("?{query}"));
    let is_read = [Method::GET, Method::HEAD].contains(request.method());
    if rest.is_none() && is_read && !is_upgrade {
        // Relative links only work below a directory.
        let location = format!("{own_path}/{query}");
        return Ok((StatusCode::MOVED_PERMANENTLY, [(LOCATION, location)]).into_response());
    }
    let path = format!("/{}", rest.unwrap_or_default());
    let prefix = own_path.strip_suffix(&path).unwrap_or(&own_path).to_owned();

    let authority = request.uri().authority().map(ToString::to_string);
    let mut forwarded = copy(&mut request, &format!("{path}{query}"))?;
    let headers = forwarded.headers_mut();
    // Links in compressed pages cannot be changed.
    headers.remove(ACCEPT_ENCODING);
    if !headers.contains_key(HOST) {
        // HTTP/2 has no such header.
        let host = authority.unwrap_or_else(|| address.to_string());
        let host = HeaderValue::from_str(&host);
        headers.insert(HOST, host.map_err(|error| ApiError::internal(&error))?);
    }

    let failed = |error: &dyn std::error::Error| {
        let message = format!("error trying to reach service: {error}");
        ApiError::new(503, "ServiceUnavailable", message)
    };
    let connection = timeout(CONNECT_TIMEOUT, access.reach(address, tls)).await;
    let connection = connection
        .map_err(|error| failed(&error))?
        .map_err(|error| failed(&error))?;
    let mut sender = handshake(connection)
        .await
        .map_err(|error| failed(&error))?;
    let response = exchange(&mut sender, forwarded, &mut request).await;
    let mut response = response.map_err(|error| failed(&error))?;
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        return Ok(response);
    }
    let headers = response.headers_mut();
    if let Some(location) = headers.get(LOCATION).and_then(|value| value.to_str().ok())
        && let Some(location) = relocate(location, &prefix)
        && let Ok(location) = HeaderValue::from_str(&location)
    {
        headers.insert(LOCATION, location);
    }
    let is_page = headers
        .get(CONTENT_TYPE)
        .is_some_and(|kind| kind.as_bytes().starts_with(b"text/html"));
    if !is_page || headers.contains_key(CONTENT_ENCODING) {
        return Ok(response);
    }
    headers.remove(CONTENT_LENGTH);
    let rewriter = Rewriter::new(prefix);
    Ok(response.map(|body| rewrite(body, rewriter)))
}

/// The same request for another server and without credentials, which are for this one. The body
/// moves, unless the connection itself is needed.
pub(super) fn copy(request: &mut Request, uri: &str) -> Result<Request, ApiError> {
    let upgrade = request.headers().get(UPGRADE).cloned();
    let mut forwarded = Request::builder()
        .method(request.method())
        .uri(uri)
        .body(Body::empty())
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let headers = forwarded.headers_mut();
    *headers = request.headers().clone();
    remove_connection_headers(headers);
    headers.remove(AUTHORIZATION);
    let impersonation: Vec<_> = headers
        .keys()
        .filter(|name| name.as_str().starts_with("impersonate-"))
        .cloned()
        .collect();
    for name in impersonation {
        headers.remove(name);
    }
    if let Some(upgrade) = upgrade {
        headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
        headers.insert(UPGRADE, upgrade);
    } else {
        *forwarded.body_mut() = std::mem::take(request.body_mut());
    }
    Ok(forwarded)
}

pub(super) async fn handshake(
    connection: impl Connection + 'static,
) -> hyper::Result<SendRequest<Body>> {
    let (sender, connection) = http1::handshake(TokioIo::new(connection)).await?;
    tokio::spawn(async move {
        if let Err(error) = connection.with_upgrades().await {
            debug!("connection to a pod failed: {error}");
        }
    });
    Ok(sender)
}

/// Send a request on, and connect the client directly to the server if both want that.
pub(super) async fn exchange(
    sender: &mut SendRequest<Body>,
    forwarded: Request,
    request: &mut Request,
) -> hyper::Result<Response> {
    let mut response = sender.send_request(forwarded).await?;
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        splice(request, &mut response);
        return Ok(response.map(|_| Body::empty()));
    }
    remove_connection_headers(response.headers_mut());
    Ok(response.map(Body::new))
}

/// Change the links in a page while it arrives.
fn rewrite(body: Body, rewriter: Rewriter) -> Body {
    let state = Some((body.into_data_stream(), rewriter));
    Body::from_stream(unfold(state, |state| async {
        let (mut body, mut rewriter) = state?;
        match body.next().await {
            Some(Ok(piece)) => {
                let piece = rewriter.add(&piece);
                Some((Ok(piece), Some((body, rewriter))))
            }
            Some(Err(error)) => Some((Err(error), None)),
            None => Some((Ok(rewriter.finish().to_vec()), None)),
        }
    }))
}

fn remove_connection_headers(headers: &mut HeaderMap) {
    let named: Vec<_> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse::<HeaderName>().ok())
        .collect();
    for name in named.into_iter().chain(CONNECTION_HEADERS) {
        headers.remove(name);
    }
}

/// Servers do not know that clients see them below `prefix`. `None` if a location is right as it
/// is.
fn relocate(location: &str, prefix: &str) -> Option<String> {
    let is_absolute = location.starts_with('/') && !location.starts_with("//");
    is_absolute.then(|| format!("{prefix}{location}"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn targets_have_a_scheme_and_a_port() {
        let target = |tls, name, port| Some(Target { tls, name, port });
        assert_eq!(Target::parse("web"), target(false, "web", ""));
        assert_eq!(Target::parse("web:80"), target(false, "web", "80"));
        assert_eq!(Target::parse("https:web:443"), target(true, "web", "443"));
        assert_eq!(Target::parse("https:web:"), target(true, "web", ""));
        for text in ["", ":80", "ftp:web:21", "a:b:c:d"] {
            assert_eq!(Target::parse(text), None, "{text}");
        }
    }

    #[test]
    fn only_addresses_of_pods_are_reached() {
        let address = |target: &str, ip: &str| {
            let pod = json!({
                "spec": {"containers": [{}, {"ports": [{"containerPort": 8080}]}]},
                "status": {"podIP": ip},
            });
            let target = Target::parse(target).expect("target");
            target.address(&pod).ok().map(|address| address.to_string())
        };
        assert_eq!(
            address("web", "10.42.0.5").as_deref(),
            Some("10.42.0.5:8080")
        );
        assert_eq!(
            address("web:81", "10.42.0.5").as_deref(),
            Some("10.42.0.5:81")
        );
        for (target, ip) in [
            ("web:0", "10.42.0.5"),
            ("web:http", "10.42.0.5"),
            ("web", ""),
            ("web", "127.0.0.1"),
            ("web", "169.254.169.254"),
            ("web", "::ffff:127.0.0.1"),
            ("web", "::1"),
            ("web", "0.0.0.0"),
        ] {
            assert_eq!(address(target, ip), None, "{target} {ip}");
        }
    }

    #[test]
    fn headers_of_the_connection_stay_behind() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("connection", "close, X-Private"),
            ("x-private", "1"),
            ("transfer-encoding", "chunked"),
            ("accept", "text/plain"),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        remove_connection_headers(&mut headers);
        assert_eq!(headers.len(), 1);
        assert!(headers.contains_key("accept"));
    }

    #[test]
    fn locations_get_the_prefix() {
        assert_eq!(relocate("/a", "/x/proxy").as_deref(), Some("/x/proxy/a"));
        for location in ["a", "//other/a", "https://other/a"] {
            assert_eq!(relocate(location, "/x/proxy"), None);
        }
    }
}
