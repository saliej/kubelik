//! Downloads through HTTPS.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::client::conn::http1;
use hyper::header::{HOST, LOCATION, USER_AGENT};
use hyper::{Request, Uri};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use super::UpgradeError;

/// How long a server can take to send anything.
const TIMEOUT: Duration = Duration::from_secs(30);
/// Websites for releases often send clients to another one.
const MAX_REDIRECTS: usize = 5;

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// Download a small file.
pub(super) fn small(url: &str, limit: u64) -> Result<Vec<u8>, UpgradeError> {
    let mut contents = Vec::new();
    download(url, limit, &mut contents)?;
    Ok(contents)
}

/// Download to a new file.
pub(super) fn file(url: &str, path: &Path, limit: u64) -> Result<(), UpgradeError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(super::io_error(path))?;
    download(url, limit, &mut file)
}

fn download(url: &str, limit: u64, output: &mut dyn Write) -> Result<(), UpgradeError> {
    let fail = |error: Failure| UpgradeError::Fetch {
        url: url.to_owned(),
        reason: error.to_string(),
    };
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    if roots.is_empty() {
        let message = "this machine has no certificate authorities, usually in the package \
                       ca-certificates";
        return Err(fail(message.into()));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let runtime = runtime.map_err(|error| fail(error.into()))?;
    runtime
        .block_on(follow(url, roots, limit, output))
        .map_err(fail)
}

async fn follow(
    url: &str,
    roots: RootCertStore,
    limit: u64,
    output: &mut dyn Write,
) -> Result<(), Failure> {
    let tls = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tls = TlsConnector::from(Arc::new(tls));
    let mut uri: Uri = url.parse()?;
    for _ in 0..=MAX_REDIRECTS {
        match get(&uri, &tls, limit, output).await? {
            Some(location) => uri = resolve(&uri, &location)?,
            None => return Ok(()),
        }
    }
    Err("there are too many redirects".into())
}

/// Where a redirect leads to.
fn resolve(from: &Uri, location: &str) -> Result<Uri, Failure> {
    let is_path = location.starts_with('/') && !location.starts_with("//");
    let target = if is_path {
        let authority = from.authority().ok_or("the URL has no host")?;
        format!("https://{authority}{location}")
    } else {
        location.to_owned()
    };
    if !target.starts_with("https://") {
        return Err(format!("it leads to {target}, which is not secure").into());
    }
    Ok(target.parse()?)
}

/// Send a request. Returns the target if the answer is a redirect.
async fn get(
    uri: &Uri,
    tls: &TlsConnector,
    limit: u64,
    output: &mut dyn Write,
) -> Result<Option<String>, Failure> {
    let host = uri.host().ok_or("the URL has no host")?;
    let address = host.trim_matches(['[', ']']);
    let port = uri.port_u16().unwrap_or(443);
    let connect = async {
        let stream = TcpStream::connect((address, port)).await?;
        let name = ServerName::try_from(address.to_owned())?;
        let stream = tls.connect(name, stream).await?;
        Ok::<_, Failure>(http1::handshake(TokioIo::new(stream)).await?)
    };
    let (mut sender, connection) = timeout(TIMEOUT, connect)
        .await
        .map_err(|_| "it takes too long to connect")??;
    // It ends with the runtime.
    tokio::spawn(connection);
    let authority = uri.authority().ok_or("the URL has no host")?;
    let path = uri.path_and_query().map_or("/", |path| path.as_str());
    let request = Request::get(path)
        .header(HOST, authority.as_str())
        .header(USER_AGENT, "knx")
        .body(Empty::<Bytes>::new())?;
    let slow = |_| "the server does not answer";
    let response = timeout(TIMEOUT, sender.send_request(request))
        .await
        .map_err(slow)??;
    let status = response.status();
    if status.is_redirection() {
        let location = response.headers().get(LOCATION).ok_or("it leads nowhere")?;
        return Ok(Some(location.to_str()?.to_owned()));
    }
    if !status.is_success() {
        return Err(format!("the server answers {status}").into());
    }
    let mut body = response.into_body();
    let mut size = 0;
    while let Some(frame) = timeout(TIMEOUT, body.frame()).await.map_err(slow)? {
        if let Ok(data) = frame?.into_data() {
            size += data.len() as u64;
            if size > limit {
                return Err("the file is too large".into());
            }
            output.write_all(&data)?;
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use rcgen::{CertifiedKey, generate_simple_self_signed};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::rustls::pki_types::PrivateKeyDer;

    use super::*;

    /// Serve one answer for each connection.
    async fn serve(answers: Vec<String>) -> (u16, RootCertStore) {
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(["localhost".to_owned()]).expect("certificate");
        let mut roots = RootCertStore::empty();
        roots.add(cert.der().clone()).expect("add");
        let key = PrivateKeyDer::try_from(signing_key.serialize_der()).expect("key");
        let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("versions")
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], key)
            .expect("configuration");
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
        let port = listener.local_addr().expect("address").port();
        tokio::spawn(async move {
            for answer in answers {
                let (stream, _) = listener.accept().await.expect("accept");
                let Ok(mut stream) = acceptor.accept(stream).await else {
                    continue;
                };
                let mut request = [0; 4096];
                let _ = stream.read(&mut request).await;
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (port, roots)
    }

    async fn fetch(port: u16, roots: RootCertStore, limit: u64) -> Result<String, String> {
        let mut output = Vec::new();
        let url = format!("https://localhost:{port}/a");
        follow(&url, roots, limit, &mut output)
            .await
            .map_err(|error| error.to_string())?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }

    fn answer(status: &str, header: &str, body: &str) -> String {
        let length = body.len();
        format!("HTTP/1.1 {status}\r\ncontent-length: {length}\r\n{header}\r\n{body}")
    }

    #[tokio::test]
    async fn redirects_lead_to_the_file() {
        let redirect = answer("302 Found", "location: /b\r\n", "");
        let (port, roots) = serve(vec![redirect, answer("200 OK", "", "content")]).await;
        assert_eq!(fetch(port, roots, 100).await, Ok("content".to_owned()));
    }

    #[tokio::test]
    async fn bad_answers_are_errors() {
        for (answer, limit, expected) in [
            (answer("404 Not Found", "", "x"), 100, "404"),
            (answer("200 OK", "", "content"), 3, "too large"),
            (
                answer("302 Found", "location: http://localhost/\r\n", ""),
                100,
                "not secure",
            ),
        ] {
            let (port, roots) = serve(vec![answer]).await;
            let error = fetch(port, roots, limit).await.expect_err("error");
            assert!(error.contains(expected), "{error}");
        }
        let (port, _) = serve(vec![answer("200 OK", "", "content")]).await;
        let error = fetch(port, RootCertStore::empty(), 100).await;
        assert!(error.expect_err("unknown").contains("certificate"));
    }
}
