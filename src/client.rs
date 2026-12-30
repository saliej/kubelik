//! `kbk status`: asks a running server about its state.

use std::fmt::Write;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::Request;
use hyper::client::conn::http1;
use hyper::header::HOST;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use thiserror::Error;
use time::OffsetDateTime;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::api::document::{items, parse_timestamp, text};
use crate::config::EffectiveConfig;
use crate::server::STATUS_PATH;
use crate::yaml;

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ANSWER: usize = 64 * 1024 * 1024;

type Failure = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, Error)]
pub enum ClientError {
    #[error(
        "{0} does not exist, so that no server was started with this data directory; \
         --mode and --data-dir select another one"
    )]
    NoServer(PathBuf),
    #[error("{path}: {source}")]
    Kubeconfig {
        path: PathBuf,
        #[source]
        source: Failure,
    },
    #[error("the server at {0} does not run")]
    NotRunning(String),
    #[error("the server at {server} does not answer: {source}")]
    Request {
        server: String,
        #[source]
        source: Failure,
    },
}

/// How to reach the server as its administrator.
struct Access {
    server: String,
    tls: ClientConfig,
}

/// Ask the server with this configuration for its status.
pub fn status(config: &EffectiveConfig) -> Result<Value, ClientError> {
    get(config, STATUS_PATH)
}

/// Get a document from the server.
pub fn get(config: &EffectiveConfig, path: &str) -> Result<Value, ClientError> {
    let (server, body) = ask(config, path)?;
    serde_json::from_slice(&body).map_err(|error| ClientError::Request {
        server,
        source: error.into(),
    })
}

/// Get a text from the server.
pub fn get_text(config: &EffectiveConfig, path: &str) -> Result<String, ClientError> {
    let (_, body) = ask(config, path)?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Send a request as the administrator. Returns the address of the server and its answer.
fn ask(config: &EffectiveConfig, target: &str) -> Result<(String, Bytes), ClientError> {
    let path = config.data_dir.join("admin.kubeconfig");
    let access = match read_access(&path) {
        Ok(access) => access,
        Err(error) => {
            let source = error.downcast_ref::<io::Error>();
            if source.is_some_and(|error| error.kind() == io::ErrorKind::NotFound) {
                return Err(ClientError::NoServer(path));
            }
            return Err(ClientError::Kubeconfig {
                path,
                source: error,
            });
        }
    };
    let server = access.server.clone();
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Failure::from)
        .and_then(|runtime| {
            runtime.block_on(async {
                timeout(TIMEOUT, request(access, target))
                    .await
                    .map_err(|_| "it takes too long")?
            })
        });
    let answered = server.clone();
    let body = result.map_err(|source| {
        let error = source.downcast_ref::<io::Error>();
        if error.is_some_and(|error| error.kind() == io::ErrorKind::ConnectionRefused) {
            ClientError::NotRunning(server)
        } else {
            ClientError::Request { server, source }
        }
    })?;
    Ok((answered, body))
}

fn read_access(path: &Path) -> Result<Access, Failure> {
    // kubectl writes YAML when it changes something.
    let config = yaml::parse(&fs::read_to_string(path)?)?;
    let find = |list: &str, name: &Value| {
        let mut entries = items(&config[list]).iter();
        entries.find(|entry| entry["name"] == *name).cloned()
    };
    let context = find("contexts", &config["current-context"]).ok_or("it has no context")?;
    let context = &context["context"];
    let cluster = find("clusters", &context["cluster"]).ok_or("it has no cluster")?;
    let user = find("users", &context["user"]).ok_or("it has no user")?;
    let (cluster, user) = (&cluster["cluster"], &user["user"]);
    let decode = |value: &Value| STANDARD.decode(value.as_str().unwrap_or_default());
    let mut roots = RootCertStore::empty();
    let authority = decode(&cluster["certificate-authority-data"])?;
    roots.add(CertificateDer::from_pem_slice(&authority)?)?;
    let certificate = CertificateDer::from_pem_slice(&decode(&user["client-certificate-data"])?)?;
    let key = PrivateKeyDer::from_pem_slice(&decode(&user["client-key-data"])?)?;
    let tls = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_client_auth_cert(vec![certificate], key)?;
    Ok(Access {
        server: text(cluster, &["server"]).to_owned(),
        tls,
    })
}

async fn request(access: Access, path: &str) -> Result<Bytes, Failure> {
    let address = access.server.trim_start_matches("https://");
    let stream = TcpStream::connect(address).await?;
    let host = stream.peer_addr()?.ip();
    let stream = TlsConnector::from(Arc::new(access.tls))
        .connect(ServerName::from(host), stream)
        .await?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
    // It ends with the runtime.
    tokio::spawn(connection);
    let request = Request::get(path)
        .header(HOST, address)
        .body(Empty::<Bytes>::new())?;
    let response = sender.send_request(request).await?;
    let status = response.status();
    let body = Limited::new(response.into_body(), MAX_ANSWER);
    let body = body.collect().await?.to_bytes();
    if !status.is_success() {
        let body: Value = serde_json::from_slice(&body)?;
        return Err(text(&body, &["message"]).to_owned().into());
    }
    Ok(body)
}

/// Whether everything works.
pub fn is_ok(status: &Value) -> bool {
    status["state"] == "ok"
}

/// Describe a status for people.
pub fn describe(status: &Value, now: OffsetDateTime) -> String {
    let mut lines = format!(
        "kubelik {} (Kubernetes {}): {}",
        text(status, &["version"]),
        text(status, &["kubernetesVersion"]),
        text(status, &["state"]),
    );
    if let Some(start) = parse_timestamp(text(status, &["startedAt"])) {
        let duration = crate::api::short_duration((now - start).whole_seconds().max(0));
        let _ = write!(lines, ", running for {duration}");
    }
    lines.push('\n');
    let mut changes = Vec::new();
    for (title, key) in [("COMPONENT", "components"), ("ADD-ON", "addons")] {
        let _ = write!(lines, "\n{title:<14}{:<11}DETAILS\n", "STATE");
        for part in items(&status[key]) {
            let drift = items(&part["drift"]);
            let mut message = text(part, &["message"]).to_owned();
            if !drift.is_empty() {
                let separator = if message.is_empty() { "" } else { "; " };
                let _ = write!(message, "{separator}changed objects: {}", drift.len());
            }
            changes.extend(drift);
            let (name, state) = (text(part, &["name"]), text(part, &["state"]));
            let line = format!("{name:<14}{state:<11}{message}");
            lines.push_str(line.trim_end());
            lines.push('\n');
        }
    }
    if !changes.is_empty() {
        lines.push_str("\nObjects of add-ons that differ from their definition:\n");
    }
    for change in changes {
        let (kind, name) = (text(change, &["kind"]), text(change, &["name"]));
        let namespace = change["namespace"].as_str();
        let namespace = namespace.map(|namespace| format!("{namespace}/"));
        let namespace = namespace.unwrap_or_default();
        let fields = items(&change["fields"]).iter().filter_map(Value::as_str);
        let fields = fields.collect::<Vec<_>>().join(", ");
        let _ = writeln!(lines, "  {kind} {namespace}{name}: {fields}");
    }
    lines
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_status_becomes_text() {
        let status = json!({
            "version": "1.2.3",
            "kubernetesVersion": "1.37.4",
            "startedAt": "1970-01-01T00:00:00Z",
            "state": "starting",
            "components": [{"name": "datastore", "state": "ok", "message": "4 KiB"}],
            "addons": [{
                "name": "dns",
                "state": "starting",
                "message": "wait",
                "drift": [{
                    "kind": "Deployment",
                    "namespace": "kube-system",
                    "name": "coredns",
                    "fields": ["spec.paused", "spec.replicas"],
                }],
            }, {"name": "storage", "state": "disabled", "message": "", "drift": []}],
        });
        let now = OffsetDateTime::UNIX_EPOCH + time::Duration::minutes(5);
        assert_eq!(
            describe(&status, now),
            "\
kubelik 1.2.3 (Kubernetes 1.37.4): starting, running for 5m

COMPONENT     STATE      DETAILS
datastore     ok         4 KiB

ADD-ON        STATE      DETAILS
dns           starting   wait; changed objects: 1
storage       disabled

Objects of add-ons that differ from their definition:
  Deployment kube-system/coredns: spec.paused, spec.replicas
"
        );
    }
}
