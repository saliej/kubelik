//! Checks whether containers work: startup, liveness, and readiness probes, and lifecycle hooks.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::body::Body;
use futures_util::StreamExt;
use hyper::client::conn::http1;
use hyper::{Request, Uri};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use time::OffsetDateTime;
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::{CryptoProvider, aws_lc_rs};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{
    ClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme,
};
use tonic::transport::Endpoint;

use super::access::{Connection, connect};
use super::worker::send_event;
use super::{Error, Node};
use crate::api::document::{items, text};
use crate::controllers::EventKind;

/// The most that is shown of the output of a failed command, or of the body of a redirect.
const MAX_OUTPUT: usize = 1024;

/// Upstream uses the same limit.
const MAX_REDIRECTS: usize = 10;

/// What a server answered.
struct Answer {
    status: u16,
    /// Where it redirects to.
    target: Option<String>,
    /// The start of the body. Only read for redirects.
    body: String,
}

/// Where a request goes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Location {
    tls: bool,
    address: SocketAddr,
    path: String,
}

impl Location {
    /// Resolve the target of a redirect. `None` if it is on another host.
    fn follow(&self, target: &str) -> Option<Self> {
        let scheme = if self.tls { "https" } else { "http" };
        let target = if target.starts_with("//") {
            format!("{scheme}:{target}")
        } else if target.contains("://") {
            target.to_owned()
        } else {
            let path = if target.starts_with('/') {
                target.to_owned()
            } else {
                let current = self.path.split('?').next().unwrap_or_default();
                let directory = current
                    .rsplit_once('/')
                    .map_or("", |(directory, _)| directory);
                format!("{directory}/{target}")
            };
            format!("{scheme}://{}{path}", self.address)
        };
        let target: Uri = target.parse().ok()?;
        let tls = target.scheme_str() == Some("https");
        let host = target.host()?.trim_matches(['[', ']']);
        let is_same = host.parse() == Ok(self.address.ip());
        let port = target.port_u16().unwrap_or(if tls { 443 } else { 80 });
        is_same.then(|| Self {
            tls,
            address: SocketAddr::new(self.address.ip(), port),
            path: target
                .path_and_query()
                .map_or_else(|| "/".to_owned(), ToString::to_string),
        })
    }
}

/// What the probes of a container found out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Health {
    pub(super) started: bool,
    pub(super) ready: bool,
}

/// The health of containers by ID.
pub(super) type HealthMap = HashMap<String, Health>;

impl Health {
    /// The state before the first probe. `old` is the reported status of the same container, which
    /// is still the best guess after a restart of the server.
    pub(super) fn initial(container: &Value, old: Option<&Value>) -> Self {
        if let Some(old) = old {
            return Self {
                started: old["started"] == true,
                ready: old["ready"] == true,
            };
        }
        let started = container["startupProbe"].is_null();
        Self {
            started,
            ready: started && container["readinessProbe"].is_null(),
        }
    }
}

pub(super) fn has_probes(container: &Value) -> bool {
    ["startupProbe", "livenessProbe", "readinessProbe"]
        .iter()
        .any(|probe| !container[*probe].is_null())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Startup,
    Liveness,
    Readiness,
}

impl fmt::Display for Kind {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str(match self {
            Self::Startup => "startup",
            Self::Liveness => "liveness",
            Self::Readiness => "readiness",
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct Findings {
    health: Health,
    /// The probe that requires a restart.
    failed: Option<Kind>,
}

/// Runs the probes of one container until it is dropped.
pub(super) struct Monitor {
    findings: Arc<Mutex<Findings>>,
    task: AbortHandle,
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Monitor {
    /// Start the probes. `changes` is notified when the findings change.
    pub(super) fn start(target: Target, health: Health, changes: Arc<Notify>) -> Self {
        let failed = None;
        let findings = Arc::new(Mutex::new(Findings { health, failed }));
        let shared = findings.clone();
        let update = move |change: &dyn Fn(&mut Findings)| {
            change(&mut shared.lock().unwrap_or_else(PoisonError::into_inner));
            changes.notify_one();
        };
        let task = tokio::spawn(async move { target.watch(health, update).await }).abort_handle();
        Self { findings, task }
    }

    fn findings(&self) -> Findings {
        *self.findings.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn health(&self) -> Health {
        self.findings().health
    }

    pub(super) fn failed(&self) -> Option<Kind> {
        self.findings().failed
    }
}

/// A container and how to reach it.
#[derive(Clone)]
pub(super) struct Target {
    pub(super) node: Arc<Node>,
    pub(super) pod: Value,
    pub(super) container: Value,
    pub(super) id: String,
    pub(super) address: Option<IpAddr>,
    pub(super) started_at: OffsetDateTime,
}

fn seconds(probe: &Value, key: &str, default: u64) -> Duration {
    Duration::from_secs(probe[key].as_u64().unwrap_or(default))
}

impl Target {
    async fn watch(&self, health: Health, update: impl Fn(&dyn Fn(&mut Findings))) {
        if !self.container["startupProbe"].is_null() && !health.started {
            let mut has_started = false;
            self.repeat(Kind::Startup, |is_healthy| {
                has_started = is_healthy;
                false
            })
            .await;
            if !has_started {
                return update(&|findings| findings.failed = Some(Kind::Startup));
            }
        }
        let is_ready = health.ready || self.container["readinessProbe"].is_null();
        update(&|findings| {
            findings.health.started = true;
            findings.health.ready = is_ready;
        });
        let liveness = self.repeat(Kind::Liveness, |is_healthy| {
            if !is_healthy {
                update(&|findings| findings.failed = Some(Kind::Liveness));
            }
            is_healthy
        });
        let mut is_ready = is_ready;
        let readiness = self.repeat(Kind::Readiness, |is_healthy| {
            if is_healthy != is_ready {
                is_ready = is_healthy;
                update(&|findings| findings.health.ready = is_healthy);
            }
            true
        });
        tokio::join!(liveness, readiness);
    }

    /// Repeat a probe, and report the result each time it reaches its threshold, until `report`
    /// returns false.
    async fn repeat(&self, kind: Kind, mut report: impl FnMut(bool) -> bool) {
        let probe = &self.container[format!("{kind}Probe")];
        if probe.is_null() {
            return;
        }
        let start = self.started_at + seconds(probe, "initialDelaySeconds", 0);
        let delay = start - OffsetDateTime::now_utc();
        sleep(delay.try_into().unwrap_or_default()).await;

        let limit = seconds(probe, "timeoutSeconds", 1).max(Duration::from_secs(1));
        let period = seconds(probe, "periodSeconds", 10).max(Duration::from_secs(1));
        // The number of equal results in a row.
        let (mut previous, mut count) = (None, 0);
        loop {
            let result = self.act(probe, limit, false).await;
            let is_healthy = result.is_ok();
            count = if previous == Some(is_healthy) {
                count + 1
            } else {
                1
            };
            previous = Some(is_healthy);
            let problem = match result {
                Ok(None) => None,
                Ok(Some(message)) => Some(("ProbeWarning", "warning", message)),
                Err(message) => Some(("Unhealthy", "failed", message)),
            };
            if let Some((reason, what, message)) = problem {
                let mut kind = kind.to_string();
                kind[..1].make_ascii_uppercase();
                let message = format!("{kind} probe {what}: {message}");
                self.event(reason, message).await;
            }
            let threshold = if is_healthy {
                probe["successThreshold"].as_u64().unwrap_or(1)
            } else {
                probe["failureThreshold"].as_u64().unwrap_or(3)
            };
            if count >= threshold && !report(is_healthy) {
                return;
            }
            sleep(period).await;
        }
    }

    pub(super) async fn event(&self, reason: &'static str, message: String) {
        let (registry, kind) = (&self.node.registry, EventKind::Warning);
        send_event(registry, &self.pod, kind, reason, message).await;
    }

    /// Do what a probe or hook describes. The error explains why it failed. A success can
    /// come with a warning.
    pub(super) async fn act(
        &self,
        handler: &Value,
        limit: Duration,
        is_hook: bool,
    ) -> Result<Option<String>, String> {
        let action = async {
            if !handler["exec"].is_null() {
                self.run(&handler["exec"], limit).await.map(|()| None)
            } else if !handler["httpGet"].is_null() && is_hook {
                // Only probes care about the answer.
                let result = self.fetch(&handler["httpGet"]).await;
                result.map(|_| None).map_err(|error| error.to_string())
            } else if !handler["httpGet"].is_null() {
                self.request(&handler["httpGet"]).await
            } else if !handler["tcpSocket"].is_null() {
                let connection = self.connect(&handler["tcpSocket"]).await;
                connection.map(|_| None).map_err(|error| error.to_string())
            } else if !handler["grpc"].is_null() {
                self.call(&handler["grpc"]).await.map(|()| None)
            } else if !handler["sleep"].is_null() {
                sleep(seconds(&handler["sleep"], "seconds", 0)).await;
                Ok(None)
            } else {
                Err("unsupported handler".to_owned())
            }
        };
        timeout(limit, action)
            .await
            .unwrap_or_else(|_| Err(format!("timeout after {} s", limit.as_secs())))
    }

    async fn run(&self, action: &Value, limit: Duration) -> Result<(), String> {
        let command = items(&action["command"]).iter();
        let command = command.filter_map(Value::as_str).map(str::to_owned);
        let client = &self.node.client;
        let result = client.run(&self.id, command.collect(), limit).await;
        let result = result.map_err(|status| status.message().to_owned())?;
        if result.exit_code == 0 {
            return Ok(());
        }
        let mut output = result.stdout;
        output.extend(result.stderr);
        output.truncate(MAX_OUTPUT);
        let output = String::from_utf8_lossy(&output);
        Err(match output.trim() {
            "" => format!("exit code {}", result.exit_code),
            output => output.to_owned(),
        })
    }

    /// Find the number of a port, which can be the name of a port of the container.
    fn port(&self, action: &Value) -> Option<u16> {
        let port = &action["port"];
        let number = match port.as_str() {
            Some(name) => items(&self.container["ports"])
                .iter()
                .find(|port| port["name"] == name)
                .map(|port| &port["containerPort"])
                .and_then(Value::as_u64)
                .or_else(|| name.parse().ok()),
            None => port.as_u64(),
        };
        number.and_then(|number| u16::try_from(number).ok())
    }

    /// The address that a probe or hook uses.
    fn socket(&self, action: &Value) -> Result<SocketAddr, Error> {
        let port = self.port(action).ok_or("unknown port")?;
        let address = match text(action, &["host"]) {
            "" => self.address.ok_or("the pod has no address")?,
            host => host.parse().map_err(|_| "the host must be an IP address")?,
        };
        Ok(SocketAddr::new(address, port))
    }

    async fn connect(&self, action: &Value) -> Result<Box<dyn Connection>, Error> {
        let address = self.socket(action)?;
        Ok(connect(self.node.namespace.as_ref(), address).await?)
    }

    async fn request(&self, action: &Value) -> Result<Option<String>, String> {
        let result = self.fetch(action).await;
        let (status, body) = result.map_err(|error| error.to_string())?;
        match status {
            200..300 => Ok(None),
            300..400 => Ok(Some(format!(
                "Probe terminated redirects, Response body: {body}"
            ))),
            status => Err(format!("HTTP probe failed with statuscode: {status}")),
        }
    }

    /// Returns the status, and the body of a redirect that leads elsewhere.
    async fn fetch(&self, action: &Value) -> Result<(u16, String), Error> {
        let path = text(action, &["path"]);
        let mut location = Location {
            tls: text(action, &["scheme"]).eq_ignore_ascii_case("https"),
            address: self.socket(action)?,
            path: match path.strip_prefix('/') {
                Some(_) => path.to_owned(),
                None => format!("/{path}"),
            },
        };
        for _ in 0..=MAX_REDIRECTS {
            let answer = self.get(action, &location).await?;
            // Another host says nothing about this container.
            match answer.target.and_then(|target| location.follow(&target)) {
                Some(next) if [301, 302, 303, 307, 308].contains(&answer.status) => {
                    location = next;
                }
                _ => return Ok((answer.status, answer.body)),
            }
        }
        Err(format!("stopped after {MAX_REDIRECTS} redirects").into())
    }

    /// Send one request.
    async fn get(&self, action: &Value, location: &Location) -> Result<Answer, Error> {
        let mut request = Request::get(location.path.parse::<Uri>()?);
        let mut has_host = false;
        for header in items(&action["httpHeaders"]) {
            let name = text(header, &["name"]);
            has_host |= name.eq_ignore_ascii_case("host");
            request = request.header(name, text(header, &["value"]));
        }
        if !has_host {
            request = request.header("host", location.address.to_string());
        }
        let request = request
            .header("user-agent", "kube-probe/1.37")
            .header("connection", "close")
            .body(Body::empty())?;
        let mut connection = connect(self.node.namespace.as_ref(), location.address).await?;
        if location.tls {
            let name = ServerName::from(location.address.ip());
            connection = Box::new(tls().connect(name, connection).await?);
        }
        let (mut sender, connection) = http1::handshake(TokioIo::new(connection)).await?;
        // The connection ends when the response is dropped.
        let task = tokio::spawn(connection);
        let read = async {
            let response = sender.send_request(request).await?;
            let target = response.headers().get("location");
            let target = target.and_then(|target| target.to_str().ok());
            let mut answer = Answer {
                status: response.status().as_u16(),
                target: target.map(str::to_owned),
                body: String::new(),
            };
            if (300..400).contains(&answer.status) {
                let mut body = Vec::new();
                let mut pieces = Body::new(response.into_body()).into_data_stream();
                while let Some(Ok(piece)) = pieces.next().await {
                    body.extend(piece);
                    if body.len() >= MAX_OUTPUT {
                        body.truncate(MAX_OUTPUT);
                        break;
                    }
                }
                answer.body = String::from_utf8_lossy(&body).trim().to_owned();
            }
            Ok(answer)
        };
        let answer = read.await;
        task.abort();
        answer
    }

    /// Use the health service that gRPC defines.
    async fn call(&self, action: &Value) -> Result<(), String> {
        let connection = self.connect(action).await;
        let connection = connection.map_err(|error| error.to_string())?;
        check(connection, text(action, &["service"])).await
    }
}

/// Ask for the health of a gRPC service.
async fn check(connection: Box<dyn Connection>, service: &str) -> Result<(), String> {
    let mut connection = Some(TokioIo::new(connection));
    // The address is required but not used.
    let endpoint = Endpoint::from_static("http://localhost");
    let channel = endpoint.connect_with_connector(tower::service_fn(move |_: Uri| {
        let connection = connection.take();
        async move { connection.ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected)) }
    }));
    let channel = channel.await.map_err(|error| error.to_string())?;
    let mut client = tonic::client::Grpc::new(channel);
    client.ready().await.map_err(|error| error.to_string())?;
    let request = HealthCheckRequest {
        service: service.to_owned(),
    };
    let path = "/grpc.health.v1.Health/Check".parse();
    let path = path.map_err(|_| "invalid path".to_owned())?;
    let codec = tonic_prost::ProstCodec::<HealthCheckRequest, HealthCheckResponse>::default();
    let response = client
        .unary(tonic::Request::new(request), path, codec)
        .await;
    match response {
        Ok(response) if response.get_ref().status == SERVING => Ok(()),
        Ok(_) => Err("service unhealthy".to_owned()),
        Err(status) => Err(status.message().to_owned()),
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct HealthCheckRequest {
    #[prost(string, tag = "1")]
    service: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct HealthCheckResponse {
    #[prost(int32, tag = "1")]
    status: i32,
}

const SERVING: i32 = 1;

/// TLS without any check of the certificate, as in upstream Kubernetes. Pods usually have
/// certificates for other names.
pub(super) fn tls() -> TlsConnector {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("the provider supports the default versions")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAll(provider)))
        .with_no_client_auth();
    TlsConnector::from(Arc::new(config))
}

#[derive(Debug)]
struct AcceptAll(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAll {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn redirects_stay_on_the_same_host() {
        let location = |text: &str| {
            let uri: Uri = text.parse().expect("uri");
            Location {
                tls: uri.scheme_str() == Some("https"),
                address: uri
                    .authority()
                    .expect("host")
                    .as_str()
                    .parse()
                    .expect("address"),
                path: uri.path_and_query().expect("path").to_string(),
            }
        };
        let start = location("http://10.42.0.5:8080/a/b?c=/d");
        for (target, expected) in [
            ("/x?y=z", "http://10.42.0.5:8080/x?y=z"),
            ("x", "http://10.42.0.5:8080/a/x"),
            ("//10.42.0.5:81/x", "http://10.42.0.5:81/x"),
            ("https://10.42.0.5", "https://10.42.0.5:443/"),
        ] {
            assert_eq!(start.follow(target), Some(location(expected)), "{target}");
        }
        for target in [
            "http://10.42.0.6:8080/",
            "https://example.org/",
            "//example.org",
        ] {
            assert_eq!(start.follow(target), None, "{target}");
        }
    }

    /// Answer one gRPC request with a status of the health service.
    async fn check_service(status: u8) -> Result<(), String> {
        use http_body_util::{BodyExt, Full};
        use hyper_util::rt::TokioExecutor;
        use hyper_util::server::conn::auto;

        let (client, server) = tokio::io::duplex(64 * 1024);
        let answer = move |request: Request<hyper::body::Incoming>| async move {
            assert_eq!(request.uri().path(), "/grpc.health.v1.Health/Check");
            let body = request.into_body().collect().await?.to_bytes();
            assert_eq!(body[..], *b"\0\0\0\0\x05\x0a\x03web");
            let trailers = [(
                "grpc-status".parse().expect("name"),
                "0".parse().expect("value"),
            )];
            let trailers = trailers.into_iter().collect();
            let message = Full::new(axum::body::Bytes::from(vec![0, 0, 0, 0, 2, 8, status]));
            let response = hyper::Response::builder()
                .header("content-type", "application/grpc")
                .body(message.with_trailers(async { Some(Ok(trailers)) }));
            Ok::<_, hyper::Error>(response.expect("response"))
        };
        tokio::spawn(async move {
            auto::Builder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(server), hyper::service::service_fn(answer))
                .await
                .map_err(|error| error.to_string())
        });
        check(Box::new(client), "web").await
    }

    #[tokio::test]
    async fn grpc_services_report_their_health() {
        assert_eq!(check_service(1).await, Ok(()));
        let unhealthy = Err("service unhealthy".to_owned());
        assert_eq!(check_service(2).await, unhealthy);
    }

    #[test]
    fn containers_with_probes_have_to_prove_their_health() {
        let health = |container: Value, old: Option<Value>| {
            let health = Health::initial(&container, old.as_ref());
            (health.started, health.ready)
        };
        assert_eq!(health(json!({}), None), (true, true));
        assert_eq!(health(json!({"livenessProbe": {}}), None), (true, true));
        assert_eq!(health(json!({"readinessProbe": {}}), None), (true, false));
        assert_eq!(health(json!({"startupProbe": {}}), None), (false, false));
        // A restart of the server must not interrupt anything.
        let old = json!({"started": true, "ready": true});
        assert_eq!(health(json!({"startupProbe": {}}), Some(old)), (true, true));
    }
}
