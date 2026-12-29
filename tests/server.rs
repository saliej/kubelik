//! Runs the compiled binary and talks to it over TLS.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use konex::pki;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

const PORT: u16 = 6443;
/// Upper limit for things that must happen. Tests do not wait this long unless they fail.
const LIMIT: Duration = Duration::from_secs(30);

/// Every server gets its own loopback address, so that the port is always free.
fn unique_address() -> String {
    static NEXT: AtomicU8 = AtomicU8::new(1);
    let process = std::process::id();
    format!(
        "127.{}.{}.{}",
        100 + (process >> 8) % 100,
        process % 256,
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

struct Setup {
    dir: TempDir,
    address: String,
}

impl Setup {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("create temp directory"),
            address: unique_address(),
        }
    }

    fn data_dir(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_knx"));
        command
            .env_clear()
            .env("HOME", self.dir.path())
            .args(["server", "--api-bind", &self.address, "--data-dir"])
            .arg(self.data_dir());
        command
    }

    /// Run a server that is expected to exit by itself.
    fn fail(&self, arguments: &[&str]) -> (Option<i32>, String) {
        let Output { status, stderr, .. } =
            self.command().args(arguments).output().expect("run server");
        (status.code(), String::from_utf8_lossy(&stderr).into_owned())
    }

    /// Start a server and wait until it reports that it is ready.
    fn start(&self) -> Server {
        let socket_path = self.dir.path().join("notify");
        let _ = fs::remove_file(&socket_path);
        let socket = UnixDatagram::bind(&socket_path).expect("bind notify socket");
        socket.set_read_timeout(Some(LIMIT)).expect("set timeout");
        let process = self
            .command()
            .env("NOTIFY_SOCKET", &socket_path)
            .stderr(Stdio::piped())
            .spawn()
            .expect("start server");
        let mut server = Server {
            process,
            socket,
            address: self.address.clone(),
            pki: self.data_dir().join("pki"),
        };
        let state = server.next_state();
        if state != "READY=1" {
            let _ = server.process.kill();
            panic!("server is not ready: {state}");
        }
        server
    }
}

struct Server {
    process: Child,
    socket: UnixDatagram,
    address: String,
    pki: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

struct Response {
    status: u16,
    body: String,
}

impl Response {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("JSON body")
    }
}

type Connection = StreamOwned<ClientConnection, TcpStream>;

impl Server {
    fn next_state(&self) -> String {
        let mut buffer = [0; 64];
        match self.socket.recv(&mut buffer) {
            Ok(length) => String::from_utf8_lossy(&buffer[..length]).into_owned(),
            Err(error) => error.to_string(),
        }
    }

    fn connect(&self, client: Option<(&Path, &str)>) -> Connection {
        let mut roots = RootCertStore::empty();
        roots
            .add(certificate(&self.pki.join("ca.crt")))
            .expect("add authority");
        let builder = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_root_certificates(roots);
        let config = match client {
            None => builder.with_no_client_auth(),
            Some((directory, name)) => builder
                .with_client_auth_cert(
                    vec![certificate(&directory.join(format!("{name}.crt")))],
                    PrivateKeyDer::from_pem_file(directory.join(format!("{name}.key")))
                        .expect("read key"),
                )
                .expect("client certificate"),
        };
        let name = ServerName::try_from(self.address.clone()).expect("server name");
        let connection = ClientConnection::new(Arc::new(config), name).expect("connection");
        let stream = TcpStream::connect((self.address.as_str(), PORT)).expect("connect");
        stream.set_read_timeout(Some(LIMIT)).expect("set timeout");
        StreamOwned::new(connection, stream)
    }

    fn request(&self, client: Option<&str>, method: &str, path: &str) -> Response {
        let mut connection = self.connect(client.map(|name| (self.pki.as_path(), name)));
        write!(
            connection,
            "{method} {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n"
        )
        .expect("send request");
        let mut response = String::new();
        connection
            .read_to_string(&mut response)
            .expect("read response");
        let (head, body) = response.split_once("\r\n\r\n").expect("header and body");
        Response {
            status: head[9..12].parse().expect("status code"),
            body: body.to_owned(),
        }
    }

    fn get(&self, client: Option<&str>, path: &str) -> Response {
        self.request(client, "GET", path)
    }

    fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .args(["-s", name, &self.process.id().to_string()])
            .status()
            .expect("run kill");
        assert!(status.success());
    }

    /// Wait for the exit and return the exit code and the log.
    fn wait(mut self) -> (Option<i32>, String) {
        let mut log = String::new();
        self.process
            .stderr
            .take()
            .expect("stderr")
            .read_to_string(&mut log)
            .expect("read log");
        (self.process.wait().expect("wait").code(), log)
    }
}

fn certificate(path: &Path) -> CertificateDer<'static> {
    CertificateDer::from_pem_file(path).expect("read certificate")
}

#[test]
fn health_and_version_are_public() {
    let setup = Setup::new();
    let server = setup.start();
    for path in ["/livez", "/readyz", "/healthz"] {
        let response = server.get(None, path);
        assert_eq!((response.status, response.body.as_str()), (200, "ok"));
    }
    let version = server.get(None, "/version").json();
    assert_eq!(
        (&version["major"], &version["minor"]),
        (&json!("1"), &json!("37"))
    );
    assert!(
        version["gitVersion"]
            .as_str()
            .is_some_and(|version| version.starts_with("v1.37.4+konex"))
    );
}

#[test]
fn access_depends_on_the_client_certificate() {
    let setup = Setup::new();
    let server = setup.start();
    for (client, path, status) in [
        (None, "/api", 401),
        (None, "/missing", 401),
        (Some("node"), "/api", 200),
        (Some("node"), "/apis", 200),
        (Some("node"), "/api/v1/secrets", 403),
        (Some("node"), "/apis/", 403),
        (Some("admin"), "/api", 200),
        (Some("admin"), "/api/v1/secrets", 404),
    ] {
        let response = server.get(client, path);
        assert_eq!(response.status, status, "{client:?} {path}");
        if status >= 400 {
            let body = response.json();
            assert_eq!(body["kind"], "Status");
            assert_eq!(body["code"], status);
        }
    }
    let response = server.request(Some("admin"), "POST", "/version");
    assert_eq!(response.status, 405);
    assert_eq!(response.json()["reason"], "MethodNotAllowed");
}

#[test]
fn certificates_of_other_authorities_are_rejected() {
    let setup = Setup::new();
    let server = setup.start();
    let other = setup.dir.path().join("other");
    pki::ensure(
        &other,
        "node",
        "127.0.0.1".parse().expect("address"),
        std::time::SystemTime::now().into(),
    )
    .expect("create other certificates");

    let mut connection = server.connect(Some((&other, "admin")));
    // With TLS 1.3 the rejection can arrive after the request was sent.
    let result = write!(connection, "GET /livez HTTP/1.1\r\nHost: test\r\n\r\n")
        .and_then(|()| connection.read(&mut [0; 16]));
    let error = result.expect_err("connection must be rejected");
    assert_ne!(error.kind(), ErrorKind::WouldBlock, "{error}");
    // Other clients are not affected.
    assert_eq!(server.get(Some("admin"), "/api").status, 200);
}

#[test]
fn discovery_lists_no_resources_yet() {
    let setup = Setup::new();
    let server = setup.start();
    let get = |path| server.get(Some("admin"), path).json();
    assert_eq!(get("/api")["versions"], json!([]));
    assert_eq!(get("/apis")["groups"], json!([]));
}

#[test]
fn signals_stop_the_server_cleanly_and_state_survives() {
    let setup = Setup::new();
    let kubeconfig = setup.data_dir().join("admin.kubeconfig");
    let mut previous = None;
    for signal in ["TERM", "INT"] {
        let server = setup.start();
        // An idle connection must not delay the shutdown.
        let mut idle = server.connect(None);
        write!(idle, "GET /livez HTTP/1.1\r\nHost: test\r\n\r\n").expect("send request");
        assert!(idle.read(&mut [0; 512]).expect("read response") > 0);

        server.signal(signal);
        assert_eq!(server.next_state(), "STOPPING=1");
        let (code, log) = server.wait();
        assert_eq!(code, Some(0), "{log}");
        assert!(log.contains("stopped") && !log.contains("WARN"), "{log}");

        let contents = fs::read_to_string(&kubeconfig).expect("read kubeconfig");
        assert!(contents.contains(&format!("https://{}:{PORT}", setup.address)));
        if let Some(previous) = previous.replace(contents.clone()) {
            assert_eq!(contents, previous, "credentials must not change");
        }
    }
    let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode(&setup.data_dir()), 0o700);
    assert_eq!(mode(&kubeconfig), 0o600);
}

#[test]
fn a_data_directory_is_used_by_one_server_only() {
    let setup = Setup::new();
    let server = setup.start();
    let (code, log) = setup.fail(&["--api-port", "6444"]);
    assert_eq!(code, Some(1));
    assert!(log.contains("in use by another process"), "{log}");
    assert_eq!(server.get(None, "/readyz").status, 200);
}

#[test]
fn a_used_port_is_reported_without_writing_a_kubeconfig() {
    let setup = Setup::new();
    let _listener = TcpListener::bind((setup.address.as_str(), PORT)).expect("bind");
    let (code, log) = setup.fail(&[]);
    assert_eq!(code, Some(1));
    assert!(
        log.contains(&format!("cannot listen on {}:{PORT}", setup.address)),
        "{log}"
    );
    assert!(!setup.data_dir().join("admin.kubeconfig").exists());
}

#[test]
fn rootful_mode_requires_root() {
    if fs::metadata("/proc/self")
        .is_ok_and(|process| std::os::unix::fs::MetadataExt::uid(&process) == 0)
    {
        return;
    }
    let setup = Setup::new();
    let (code, log) = setup.fail(&["--mode", "rootful"]);
    assert_eq!(code, Some(1));
    assert!(log.contains("requires root"), "{log}");
    assert!(!setup.data_dir().exists());
}
