//! Sends questions of the registry to webhooks.

use std::error::Error as StdError;
use std::net::IpAddr;
use std::sync::mpsc;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use axum::http::header::{ACCEPT, CONTENT_TYPE, HOST, USER_AGENT};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use http_body_util::{BodyExt, Limited};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::client::{WebPkiServerVerifier, verify_server_name};
use tokio_rustls::rustls::crypto::{
    CryptoProvider, aws_lc_rs, verify_tls12_signature, verify_tls13_signature,
};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use tokio_rustls::rustls::server::ParsedCertificate;
use tokio_rustls::rustls::{
    ClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore, SignatureScheme,
};
use x509_parser::parse_x509_certificate;

use super::proxy;
use crate::agent::{Access, Connection};
use crate::api::document::text;
use crate::api::{Caller, Registry, registration};
use crate::pki::Credentials;

/// The largest answer that the server reads.
const MAX_ANSWER: usize = 3 * 1024 * 1024 * 2;

pub(super) type Failure = Box<dyn StdError + Send + Sync>;

pub(super) struct HttpCaller {
    /// Missing if this server does not run Pods.
    pub access: Option<Access>,
    pub runtime: Handle,
}

/// Where a webhook is.
struct Destination {
    host: String,
    port: u16,
    /// With the timeout.
    path: String,
    /// The address of a Pod. Without it, `host` is a name outside of the cluster.
    address: Option<std::net::SocketAddr>,
}

impl Destination {
    fn find(registry: &Registry, client: &Value, timeout: Duration) -> Result<Self, String> {
        let seconds = timeout.as_secs();
        if let Some(url) = client["url"].as_str() {
            let (host, port, path) = registration::parse_url(url)?;
            return Ok(Self {
                host: host.to_owned(),
                port,
                path: format!("{path}?timeout={seconds}s"),
                address: None,
            });
        }
        let service = &client["service"];
        let (name, namespace) = (text(service, &["name"]), text(service, &["namespace"]));
        let port = service["port"].as_u64().unwrap_or(443);
        let port = u16::try_from(port).map_err(|_| "the port is not valid")?;
        let address = proxy::find_server(registry, namespace, name, port);
        let path = text(service, &["path"]);
        Ok(Self {
            host: format!("{name}.{namespace}.svc"),
            port,
            path: format!("/{}?timeout={seconds}s", path.trim_start_matches('/')),
            address: Some(address.map_err(|error| error.message)?),
        })
    }

    /// The address as the user knows it.
    fn url(&self) -> String {
        format!("https://{}{}", self.authority(), self.path)
    }

    fn authority(&self) -> String {
        match self.host.parse() {
            Ok(IpAddr::V6(address)) => format!("[{address}]:{}", self.port),
            _ => format!("{}:{}", self.host, self.port),
        }
    }
}

impl Caller for HttpCaller {
    fn call(
        &self,
        registry: &Registry,
        client: &Value,
        question: &Value,
        limit: Duration,
    ) -> Result<Value, String> {
        let destination = Destination::find(registry, client, limit)?;
        let url = destination.url();
        let failed = move |error: &dyn std::fmt::Display| format!("Post {url:?}: {error}");
        let tls = tls(text(client, &["caBundle"]), false, None).map_err(|error| failed(&error))?;
        let access = self.access.clone();
        let body = question.to_string();
        // The registry works in threads that may block.
        let (sender, receiver) = mpsc::sync_channel(1);
        self.runtime.spawn(async move {
            let result = timeout(limit, send(access, destination, tls, body)).await;
            let result = match result {
                Ok(result) => result.map_err(|error| failed(&error)),
                Err(_) => Err(failed(&"context deadline exceeded")),
            };
            // The other side always waits.
            let _ = sender.send(result);
        });
        receiver
            .recv()
            .unwrap_or_else(|_| Err("the server stops".to_owned()))
    }
}

async fn send(
    access: Option<Access>,
    destination: Destination,
    tls: TlsConnector,
    body: String,
) -> Result<Value, Failure> {
    let connection: Box<dyn Connection> = match destination.address {
        Some(address) => {
            let access = access.ok_or("this server does not run pods")?;
            access.reach(address, false).await?
        }
        None => Box::new(TcpStream::connect((destination.host.as_str(), destination.port)).await?),
    };
    let name = ServerName::try_from(destination.host.clone())?;
    let connection = tls.connect(name, connection).await?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(connection)).await?;
    let connection = tokio::spawn(connection);
    let request = Request::post(&destination.path)
        .header(HOST, destination.authority())
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .header(USER_AGENT, "kube-apiserver-admission")
        .body(Body::from(body))?;
    let read = async {
        let response = sender.send_request(request).await?;
        let status = response.status();
        let answer = Limited::new(response.into_body(), MAX_ANSWER)
            .collect()
            .await?
            .to_bytes();
        if !status.is_success() {
            return Err(format!("the server answered with {status}").into());
        }
        Ok(serde_json::from_slice(&answer)?)
    };
    let result = read.await;
    connection.abort();
    result
}

/// Prepare a connection to a server whose certificate has to come from an authority. Without a
/// bundle, these are the ones that the system trusts. With `identity`, this server also shows a
/// certificate.
pub(super) fn tls(
    bundle: &str,
    is_insecure: bool,
    identity: Option<&Credentials>,
) -> Result<TlsConnector, Failure> {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let mut roots = RootCertStore::empty();
    let mut own = Vec::new();
    if is_insecure {
        // Nothing is compared.
    } else if bundle.is_empty() {
        // Reading them takes too long for every connection.
        static SYSTEM: LazyLock<RootCertStore> = LazyLock::new(|| {
            let mut roots = RootCertStore::empty();
            for certificate in rustls_native_certs::load_native_certs().certs {
                // Some systems contain certificates that nobody can use.
                let _ = roots.add(certificate);
            }
            roots
        });
        roots.clone_from(&SYSTEM);
    } else {
        let bundle = STANDARD.decode(bundle)?;
        for certificate in CertificateDer::pem_slice_iter(&bundle) {
            let certificate = certificate.map_err(|error| format!("caBundle: {error}"))?;
            roots.add(certificate.clone())?;
            own.push(certificate);
        }
    }
    let usual = if is_insecure {
        None
    } else {
        let usual = WebPkiServerVerifier::builder_with_provider(roots.into(), provider.clone());
        let usual = usual.build();
        Some(usual.map_err(|error| format!("caBundle: {error}"))?)
    };
    let verifier = Verifier {
        usual,
        own,
        provider: provider.clone(),
    };
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier));
    let config = match identity {
        None => config.with_no_client_auth(),
        Some(Credentials { certificate, key }) => {
            let certificate = CertificateDer::from_pem_slice(certificate.as_bytes())?;
            let key = PrivateKeyDer::from_pem_slice(key.as_bytes())?;
            config.with_client_auth_cert(vec![certificate], key)?
        }
    };
    Ok(TlsConnector::from(Arc::new(config)))
}

/// Also accepts a server whose own certificate is in the bundle. Many webhooks create one that signs
/// itself, which the usual verification refuses because it is an authority.
#[derive(Debug)]
struct Verifier {
    /// Missing if any certificate is right.
    usual: Option<Arc<WebPkiServerVerifier>>,
    own: Vec<CertificateDer<'static>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        certificate: &CertificateDer<'_>,
        others: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let Some(usual) = &self.usual else {
            return Ok(ServerCertVerified::assertion());
        };
        if !self.own.contains(certificate) {
            return usual.verify_server_cert(certificate, others, name, ocsp, now);
        }
        verify_server_name(&ParsedCertificate::try_from(certificate)?, name)?;
        let is_valid = parse_x509_certificate(certificate).is_ok_and(|(_, certificate)| {
            let validity = certificate.validity();
            let now = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
            (validity.not_before.timestamp()..=validity.not_after.timestamp()).contains(&now)
        });
        if is_valid {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General("the certificate has expired".to_owned()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls12_signature(message, certificate, signed, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls13_signature(message, certificate, signed, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}
