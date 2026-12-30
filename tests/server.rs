//! Runs the compiled binary and talks to it over TLS.

use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use ::aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use kubelik::pki;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

const PORT: u16 = 6443;
const PODS: &str = "/api/v1/namespaces/default/pods";
const JSON: &str = "Content-Type: application/json\r\n";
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
        let mut command = Command::new(env!("CARGO_BIN_EXE_kbk"));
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
        let interval = Duration::from_millis(100);
        socket
            .set_read_timeout(Some(interval))
            .expect("set timeout");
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
        let start = Instant::now();
        let mut state = server.next_state();
        // A server that has stopped never becomes ready.
        while state != "READY=1"
            && start.elapsed() < LIMIT
            && matches!(server.process.try_wait(), Ok(None))
        {
            state = server.next_state();
        }
        let timeout = server.socket.set_read_timeout(Some(LIMIT));
        timeout.expect("set timeout");
        if state != "READY=1" {
            let _ = server.process.kill();
            panic!("server is not ready: {state}");
        }
        server
    }
}

/// Run another command for the data directory. Returns the exit code, the output, and the errors.
fn kbk(setup: &Setup, arguments: &[&str]) -> (Option<i32>, String, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = Command::new(env!("CARGO_BIN_EXE_kbk"))
        .env_clear()
        .env("HOME", setup.dir.path())
        .current_dir(setup.dir.path())
        .args(arguments)
        .arg("--data-dir")
        .arg(setup.data_dir())
        .output()
        .expect("run kbk");
    let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
    (status.code(), text(stdout), text(stderr))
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
    /// Status line and headers in lower case.
    head: String,
    body: String,
}

impl Response {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("JSON body")
    }
}

type Connection = StreamOwned<ClientConnection, TcpStream>;
type Lines = std::io::Lines<BufReader<Connection>>;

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
        self.send(client, method, path, "", "")
    }

    /// Send a request with additional header lines, which must end with a line break.
    fn send(
        &self,
        client: Option<&str>,
        method: &str,
        path: &str,
        headers: &str,
        body: &str,
    ) -> Response {
        let mut connection = self.connect(client.map(|name| (self.pki.as_path(), name)));
        write!(
            connection,
            "{method} {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\
             Content-Length: {}\r\n{headers}\r\n{body}",
            body.len()
        )
        .expect("send request");
        let mut response = String::new();
        connection
            .read_to_string(&mut response)
            .expect("read response");
        let (head, body) = response.split_once("\r\n\r\n").expect("header and body");
        Response {
            status: head[9..12].parse().expect("status code"),
            head: head.to_ascii_lowercase(),
            body: body.to_owned(),
        }
    }

    fn create(&self, path: &str, body: &Value) -> Response {
        self.send(Some("admin"), "POST", path, JSON, &body.to_string())
    }

    /// Start a watch and return its lines.
    fn watch(&self, path: &str) -> Lines {
        let mut connection = self.connect(Some((self.pki.as_path(), "admin")));
        // HTTP/1.0 responses are not split into chunks.
        write!(connection, "GET {path} HTTP/1.0\r\n\r\n").expect("send request");
        let mut lines = BufReader::new(connection).lines();
        let status = lines.next().expect("status").expect("read status");
        assert!(status.contains(" 200 "), "{status}");
        while !lines
            .next()
            .expect("header")
            .expect("read header")
            .is_empty()
        {}
        lines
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
            .is_some_and(|version| version.starts_with("v1.37.4+kubelik"))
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
        (Some("node"), "/api/", 200),
        (Some("node"), "/apis/", 200),
        (Some("node"), "/api/v1/secrets", 403),
        (Some("node"), "/api/v1/pods", 403),
        (None, "/api/v1/pods", 401),
        (Some("admin"), "/api/v1/pods", 200),
        (Some("node"), "/missing", 403),
        (Some("node"), "/apis/apps/v1", 200),
        (Some("node"), "/apis/apps/v1/deployments", 403),
        (Some("admin"), "/apis/apps/v1/deployments", 200),
        (Some("admin"), "/apis/apps/v1/pods", 404),
        (Some("admin"), "/apis//v1/pods", 404),
        (Some("admin"), "/api", 200),
        (Some("admin"), "/api/v1/secrets", 200),
        (Some("admin"), "/api/v1/others", 404),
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
fn discovery_lists_the_resources() {
    let setup = Setup::new();
    let server = setup.start();
    let get = |path| server.get(Some("admin"), path).json();
    assert_eq!(get("/api")["versions"], json!(["v1"]));
    let resources = get("/api/v1")["resources"].clone();
    let names: Vec<_> = resources
        .as_array()
        .expect("resources")
        .iter()
        .filter_map(|resource| resource["name"].as_str())
        .filter(|name| !name.contains('/'))
        .collect();
    assert_eq!(
        names,
        [
            "configmaps",
            "endpoints",
            "events",
            "limitranges",
            "namespaces",
            "nodes",
            "persistentvolumeclaims",
            "persistentvolumes",
            "pods",
            "podtemplates",
            "replicationcontrollers",
            "resourcequotas",
            "secrets",
            "serviceaccounts",
            "services"
        ]
    );

    // kubectl does not create objects without this.
    let index = get("/openapi/v3");
    let path = index["paths"]["api/v1"]["serverRelativeURL"]
        .as_str()
        .expect("path");
    let patch = get(path)["paths"]["/api/v1/namespaces/{namespace}/pods/{name}"]["patch"].clone();
    assert_eq!(patch["x-kubernetes-group-version-kind"]["kind"], "Pod");
    assert_eq!(patch["parameters"][0]["name"], "fieldValidation");
    // Lists are only accepted if this contains the types of their objects.
    let pod = &get("/openapi/v2")["definitions"]["io.k8s.core.v1.Pod"];
    assert_eq!(pod["x-kubernetes-group-version-kind"][0]["kind"], "Pod");
    let groups = get("/apis")["groups"].clone();
    assert_eq!(groups[1]["preferredVersion"]["groupVersion"], "apps/v1");
    let names = groups.as_array().expect("groups").iter();
    let names: Vec<_> = names.map(|group| group["name"].as_str()).collect();
    let names: Vec<_> = names.into_iter().flatten().collect();
    assert_eq!(
        names,
        [
            "apiregistration.k8s.io",
            "apps",
            "events.k8s.io",
            "authentication.k8s.io",
            "authorization.k8s.io",
            "autoscaling",
            "batch",
            "certificates.k8s.io",
            "networking.k8s.io",
            "policy",
            "rbac.authorization.k8s.io",
            "storage.k8s.io",
            "admissionregistration.k8s.io",
            "apiextensions.k8s.io",
            "scheduling.k8s.io",
            "coordination.k8s.io",
            "node.k8s.io",
            "discovery.k8s.io",
            "flowcontrol.apiserver.k8s.io",
            "resource.k8s.io",
            "storagemigration.k8s.io",
            "helm.kubelik.dev",
            "metrics.k8s.io",
        ]
    );
    let usage = "/apis/metrics.k8s.io/v1beta1";
    assert_eq!(get(usage)["resources"][1]["kind"], "PodMetrics");
    // This server runs no Pods, so that there is nothing to measure.
    let path = format!("{usage}/namespaces/default/pods");
    let pods = get(&path);
    assert_eq!(pods["kind"], "PodMetricsList");
    assert_eq!(pods["items"], json!([]));
    let unknown = format!("{usage}/nodes/other");
    assert_eq!(server.get(Some("admin"), &unknown).status, 404);
    assert_eq!(get("/apis/apps")["name"], "apps");
    assert_eq!(
        get("/apis/apps/v1")["resources"][0]["name"],
        "controllerrevisions"
    );
    assert_eq!(get("/openapi/v3/apis/apps/v1")["openapi"], "3.0.0");
    for path in [
        "/apis/other",
        "/apis/other/v1",
        "/apis/apps/v2",
        "/apis/apps/v2/namespaces/default/deployments",
        "/apis/metrics.k8s.io/v1",
        "/openapi/v3/apis/other/v1",
    ] {
        assert_eq!(server.get(Some("admin"), path).status, 404, "{path}");
    }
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
        // Neither must a watch.
        let mut watch = server.watch("/api/v1/namespaces?watch=1");
        assert!(next(&mut watch)["type"] == "ADDED");

        server.signal(signal);
        assert_eq!(server.next_state(), "STOPPING=1");
        let (code, log) = server.wait();
        assert_eq!(code, Some(0), "{log}");
        assert!(log.contains("stopped"), "{log}");
        let is_expected =
            |line: &&str| line.contains("this build does not contain a container runtime");
        let mut warnings = log.lines().filter(|line| line.contains("WARN"));
        assert!(warnings.all(|line| is_expected(&line)), "{log}");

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

#[test]
fn the_data_directory_is_private() {
    let setup = Setup::new();
    let directory = setup.data_dir();
    let set_mode = |mode| {
        fs::set_permissions(&directory, fs::Permissions::from_mode(mode)).expect("set mode");
    };
    fs::create_dir_all(directory.join("documents")).expect("create directory");
    set_mode(0o755);
    let (code, log) = setup.fail(&[]);
    assert_eq!(code, Some(1));
    assert!(log.contains("chmod 700"), "{log}");
    assert!(!directory.join("kubelik.db").exists());

    fs::remove_dir(directory.join("documents")).expect("remove directory");
    let _server = setup.start();
    let mode = fs::metadata(&directory).expect("metadata").permissions();
    assert_eq!(mode.mode() & 0o777, 0o700);
}

fn pod(name: &str) -> Value {
    json!({
        "metadata": {"name": name, "labels": {"app": name}},
        // Without a scheduler nothing else changes the pod.
        "spec": {
            "schedulerName": "none",
            "containers": [{"name": "main", "image": "nginx:1"}],
        },
    })
}

fn next(lines: &mut Lines) -> Value {
    let line = lines.next().expect("open stream").expect("read line");
    serde_json::from_str(&line).expect("JSON line")
}

#[test]
fn objects_are_created_read_changed_and_deleted() {
    let setup = Setup::new();
    let server = setup.start();
    let created = server.create(PODS, &pod("web"));
    assert_eq!(created.status, 201);
    let path = format!("{PODS}/web");
    let send = |method, path: &str, headers, body: &str| {
        server.send(Some("admin"), method, path, headers, body)
    };
    assert_eq!(server.get(Some("admin"), &path).json(), created.json());

    let merge = "Content-Type: application/merge-patch+json\r\n";
    let patched = send(
        "PATCH",
        &path,
        merge,
        r#"{"metadata":{"labels":{"a":"b"}}}"#,
    );
    assert_eq!(
        patched.json()["metadata"]["labels"],
        json!({"app": "web", "a": "b"})
    );
    let conflict = send("PUT", &path, JSON, &created.body);
    assert_eq!(
        (conflict.status, conflict.json()["reason"].as_str()),
        (409, Some("Conflict"))
    );
    assert_eq!(send("PUT", &path, JSON, &patched.body).status, 200);

    let list = server
        .get(Some("admin"), "/api/v1/pods?labelSelector=a%3Db")
        .json();
    assert_eq!(
        (&list["kind"], &list["items"][0]),
        (&json!("PodList"), &patched.json())
    );

    let deleted = send("DELETE", &path, "", "").json();
    assert_eq!(
        (&deleted["status"], &deleted["details"]["name"]),
        (&json!("Success"), &json!("web"))
    );
    assert_eq!(server.get(Some("admin"), &path).status, 404);
}

#[test]
fn pods_are_bound_and_report_their_status() {
    let setup = Setup::new();
    let server = setup.start();
    server.create(PODS, &pod("web"));
    let binding = json!({"target": {"name": "node-1"}});
    let path = format!("{PODS}/web");
    assert_eq!(
        server.create(&format!("{path}/binding"), &binding).status,
        201
    );
    let strategic = "Content-Type: application/strategic-merge-patch+json\r\n";
    let body = r#"{"status":{"phase":"Running","conditions":[{"type":"Ready","status":"True"}]}}"#;
    let status = server.send(
        Some("admin"),
        "PATCH",
        &format!("{path}/status"),
        strategic,
        body,
    );
    let web = status.json();
    assert_eq!(web["spec"]["nodeName"], "node-1");
    assert_eq!(web["status"]["phase"], "Running");
    // Conditions are merged by type.
    assert_eq!(
        web["status"]["conditions"].as_array().map(Vec::len),
        Some(2)
    );
}

#[test]
fn unsupported_requests_are_refused_clearly() {
    let setup = Setup::new();
    let server = setup.start();
    let path = format!("{PODS}/web");
    let body = pod("web").to_string();
    let large = " ".repeat(3 * 1024 * 1024 + 1);
    let apply = "Content-Type: application/apply-patch+yaml\r\n";
    let protobuf = "Content-Type: application/vnd.kubernetes.protobuf\r\n";
    for (method, path, headers, body, status) in [
        ("POST", PODS, protobuf, body.as_str(), 400),
        ("PATCH", &path, apply, &body, 422),
        (
            "PATCH",
            &format!("{path}?fieldManager=a"),
            apply,
            "a: [b",
            400,
        ),
        ("POST", PODS, JSON, "{", 400),
        ("POST", PODS, JSON, &large, 413),
        ("POST", "/api/v1/pods", JSON, &body, 405),
        ("DELETE", "/api/v1/pods", "", "", 405),
        ("DELETE", "/api/v1/namespaces", "", "", 405),
        ("POST", &format!("{PODS}?dryRun=Some"), JSON, &body, 400),
        (
            "POST",
            &format!("{PODS}?fieldValidation=Maybe"),
            JSON,
            &body,
            400,
        ),
        ("GET", PODS, "Accept: application/yaml\r\n", "", 406),
        ("GET", "/api/v1/pods/web", "", "", 404),
        ("GET", "/api/v1/namespaces/default/pods/", "", "", 404),
        ("GET", "/api/v1/namespaces/default/nodes", "", "", 404),
        ("GET", &format!("{path}/log"), "", "", 404),
        (
            "GET",
            "/api/v1/pods?watch=1&sendInitialEvents=true",
            "",
            "",
            422,
        ),
        ("GET", "/api/v1/pods?watch=1&resourceVersion=x", "", "", 400),
    ] {
        let response = server.send(Some("admin"), method, path, headers, body);
        assert_eq!(response.status, status, "{method} {path} {headers}");
        assert_eq!(response.json()["kind"], "Status");
    }
    assert_eq!(server.get(Some("admin"), PODS).json()["items"], json!([]));
}

/// Browsers add a client certificate to the requests of any page.
#[test]
fn pages_of_other_sites_cannot_use_the_certificate() {
    let setup = Setup::new();
    let server = setup.start();
    let body = pod("web").to_string();
    let send = |method: &str, path: &str, headers: &str, body: &str| {
        server
            .send(Some("admin"), method, path, headers, body)
            .status
    };
    for site in ["cross-site", "same-site"] {
        let site = format!("Sec-Fetch-Site: {site}\r\n");
        assert_eq!(send("POST", PODS, &site, &body), 403);
        assert_eq!(send("DELETE", PODS, &site, ""), 403);
        assert_eq!(send("GET", PODS, &site, ""), 200);
        let upgrade = format!("{site}Connection: Upgrade\r\nUpgrade: websocket\r\n");
        let path = format!("{PODS}/web/exec?command=id");
        assert_eq!(send("GET", &path, &upgrade, ""), 403);
    }
    assert_eq!(
        send(
            "POST",
            PODS,
            &format!("{JSON}Sec-Fetch-Site: same-origin\r\n"),
            &body
        ),
        201
    );

    // Chromium does not send this header for WebSockets.
    let connect = |headers: &str| {
        let upgrade = "Connection: Upgrade\r\nUpgrade: websocket\r\n";
        let path = format!("{PODS}/missing/exec?command=id");
        send("GET", &path, &format!("{upgrade}{headers}"), "")
    };
    let browser = "User-Agent: Mozilla/5.0\r\n";
    for origin in [
        "https://example.com",
        "http://test",
        "https://test:8443",
        "null",
    ] {
        let headers = format!("{browser}Origin: {origin}\r\n");
        assert_eq!(connect(&headers), 403, "{origin}");
        assert_eq!(send("DELETE", PODS, &headers, ""), 403, "{origin}");
        assert_eq!(send("GET", PODS, &headers, ""), 200, "{origin}");
    }
    for allowed in [
        String::new(),
        format!("{browser}Origin: https://test\r\n"),
        format!("{browser}Origin: https://TEST:443\r\n"),
        // What the conformance tests of Kubernetes send, and other programs with the same library.
        "User-Agent: e2e.test/v1.37.4 (linux/amd64)\r\nOrigin: http://localhost\r\n".to_owned(),
        "Origin: http://localhost\r\n".to_owned(),
        // A page that `kubectl proxy` serves.
        format!("{browser}Origin: http://localhost:8001\r\nX-Forwarded-For: 127.0.0.1\r\n"),
    ] {
        assert_eq!(connect(&allowed), 404, "{allowed}");
    }
}

#[test]
fn dry_runs_answer_without_changes() {
    let setup = Setup::new();
    let server = setup.start();
    let path = format!("{PODS}/web");
    let dry = format!("{path}?dryRun=All");
    let created = server.create(&format!("{PODS}?dryRun=All"), &pod("web"));
    assert_eq!(created.status, 201);
    let created = created.json();
    assert!(created["metadata"]["uid"].is_string());
    assert!(created["metadata"]["resourceVersion"].is_null());
    assert_eq!(server.get(Some("admin"), &path).status, 404);

    server.create(PODS, &pod("web"));
    let conflict = server.create(&format!("{PODS}?dryRun=All"), &pod("web"));
    assert_eq!(conflict.status, 409);
    let before = server.get(Some("admin"), &path).json();
    let merge = "Content-Type: application/merge-patch+json\r\n";
    let patch = r#"{"metadata": {"labels": {"a": "b"}}}"#;
    let patched = server
        .send(Some("admin"), "PATCH", &dry, merge, patch)
        .json();
    assert_eq!(patched["metadata"]["labels"]["a"], "b");
    // Otherwise `kubectl diff` would show it.
    assert_eq!(
        patched["metadata"]["resourceVersion"],
        before["metadata"]["resourceVersion"]
    );
    let options = r#"{"kind": "DeleteOptions", "apiVersion": "v1", "dryRun": ["All"]}"#;
    let eviction =
        r#"{"kind": "Eviction", "apiVersion": "policy/v1", "deleteOptions": {"dryRun": ["All"]}}"#;
    for (method, path, body, status) in [
        ("DELETE", dry.as_str(), "", 200),
        ("DELETE", &path, options, 200),
        ("DELETE", PODS, options, 200),
        ("DELETE", "/api/v1/namespaces/default?dryRun=All", "", 403),
        ("POST", &format!("{path}/eviction"), eviction, 201),
    ] {
        let response = server.send(Some("admin"), method, path, JSON, body);
        assert_eq!(response.status, status, "{method} {path}");
    }
    let namespace = json!({"metadata": {"name": "team"}});
    server.create("/api/v1/namespaces", &namespace);
    let team = "/api/v1/namespaces/team";
    let deleted = server.request(Some("admin"), "DELETE", &format!("{team}?dryRun=All"));
    assert_eq!(deleted.json()["status"]["phase"], "Terminating");
    assert_eq!(
        server.get(Some("admin"), team).json()["status"]["phase"],
        "Active"
    );
    assert_eq!(server.get(Some("admin"), &path).json(), before);
}

#[test]
fn events_exist_in_two_groups() {
    let setup = Setup::new();
    let server = setup.start();
    let new = "/apis/events.k8s.io/v1/namespaces/default/events";
    let core = "/api/v1/namespaces/default/events";
    let event = json!({
        "apiVersion": "events.k8s.io/v1",
        "kind": "Event",
        "metadata": {"name": "a"},
        "eventTime": "2026-01-01T00:00:00.000000Z",
        "reportingController": "example.com/test",
        "reportingInstance": "test-1",
        "action": "Testing",
        "reason": "Tested",
        "type": "Normal",
        "note": "first",
        "regarding": {"kind": "Pod", "name": "web", "namespace": "default"},
    });
    let mut incomplete = event.clone();
    incomplete["action"] = Value::Null;
    assert_eq!(server.create(new, &incomplete).status, 422);
    let created = server.create(&format!("{new}?fieldValidation=Strict"), &event);
    assert_eq!(created.status, 201, "{}", created.json());
    assert_eq!(created.json()["regarding"], event["regarding"]);
    let stored = server.get(Some("admin"), &format!("{core}/a")).json();
    assert_eq!(stored["message"], "first");
    assert_eq!(stored["involvedObject"], event["regarding"]);
    assert_eq!(stored["reportingComponent"], "example.com/test");
    let query = format!("{core}?fieldSelector=source=example.com/test");
    let found = server.get(Some("admin"), &query).json();
    assert_eq!(found["items"][0]["message"], "first");

    let merge = "Content-Type: application/merge-patch+json\r\n";
    let path = format!("{new}/a");
    let patch = r#"{"note": "second"}"#;
    let patched = server.send(Some("admin"), "PATCH", &path, merge, patch);
    assert_eq!(patched.json()["note"], "second");
    let mut changed = patched.json();
    changed["series"] = json!({"count": 2, "lastObservedTime": "2026-01-01T00:00:00.000000Z"});
    let replaced = server.send(Some("admin"), "PUT", &path, JSON, &changed.to_string());
    assert_eq!(replaced.json()["series"]["count"], 2);
    let list = |query: &str| server.get(Some("admin"), &format!("{new}?{query}")).json();
    let found = list("fieldSelector=regarding.name=web");
    assert_eq!(found["apiVersion"], "events.k8s.io/v1");
    assert_eq!(found["items"][0]["note"], "second");
    assert_eq!(found["items"][0]["apiVersion"], "events.k8s.io/v1");
    assert_eq!(list("fieldSelector=regarding.name=db")["items"], json!([]));
    assert_eq!(
        server.request(Some("admin"), "DELETE", &path).json()["details"]["group"],
        "events.k8s.io"
    );
    assert_eq!(server.get(Some("admin"), core).json()["items"], json!([]));
}

#[test]
fn unknown_fields_cause_a_warning_header() {
    let setup = Setup::new();
    let server = setup.start();
    let mut document = pod("web");
    document["spec"]["colour"] = "red".into();
    let strict = format!("{PODS}?fieldValidation=Strict");
    assert_eq!(server.create(&strict, &document).status, 400);
    let response = server.create(PODS, &document);
    assert_eq!(response.status, 201);
    let warning = r#"warning: 299 - "unknown field \"spec.colour\"""#;
    assert!(response.head.contains(warning), "{}", response.head);

    let twice = document.to_string().replace(
        r#""colour":"red""#,
        r#""colour":"red","nodeName":"a","nodeName":"b""#,
    );
    let send = |path: &str| server.send(Some("admin"), "POST", path, JSON, &twice);
    let message = send(&strict).json()["message"].clone();
    let message = message.as_str().expect("message");
    let expected =
        r#"strict decoding error: unknown field "spec.colour", duplicate field "spec.nodeName""#;
    assert!(message.ends_with(expected), "{message}");
    let ignore = format!("{PODS}?dryRun=All&fieldValidation=Ignore");
    assert!(!send(&ignore).head.contains("warning"));
}

#[test]
fn lists_have_parts() {
    let setup = Setup::new();
    let server = setup.start();
    for name in ["a", "b", "c"] {
        server.create(PODS, &pod(name));
    }
    let get = |query: &str| server.send(Some("admin"), "GET", &format!("{PODS}?{query}"), "", "");
    let first = get("limit=2").json();
    assert_eq!(first["metadata"]["remainingItemCount"], 1);
    let token = first["metadata"]["continue"].as_str().expect("token");
    let revision = first["metadata"]["resourceVersion"].as_str().expect("text");
    server.create(PODS, &pod("d"));
    let second = get(&format!("limit=2&continue={token}")).json();
    assert_eq!(second["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(second["metadata"], json!({"resourceVersion": revision}));
    let exact = format!("resourceVersion={revision}&resourceVersionMatch=Exact");
    let exact = get(&exact).json();
    assert_eq!(exact["items"].as_array().map(Vec::len), Some(3));
    for query in [
        "limit=x".to_owned(),
        "resourceVersionMatch=Exact".to_owned(),
        "resourceVersionMatch=Some".to_owned(),
        format!("continue={token}&resourceVersion={revision}"),
    ] {
        assert_eq!(get(&query).status, 400, "{query}");
    }
}

#[test]
fn users_define_types() {
    let setup = Setup::new();
    let server = setup.start();
    let definitions = "/apis/apiextensions.k8s.io/v1/customresourcedefinitions";
    let schema = json!({"type": "object", "properties": {"spec": {
        "type": "object",
        "description": "What the user wants",
        "properties": {"color": {"type": "string"}, "any": {"type": "object", "nullable": true}},
    }}});
    let version = |name: &str, is_new: bool| {
        json!({
            "name": name,
            "served": true,
            "storage": is_new,
            "deprecated": !is_new,
            "schema": {"openAPIV3Schema": schema},
        })
    };
    let definition = json!({
        "metadata": {"name": "widgets.example.org"},
        "spec": {
            "group": "example.org",
            "scope": "Namespaced",
            "names": {"plural": "widgets", "kind": "Widget"},
            "versions": [version("v1beta1", false), version("v1", true)],
        },
    });
    server.create(definitions, &definition);
    let get = |path: &str| server.get(Some("admin"), path).json();
    let group = get("/apis/example.org");
    assert_eq!(group["preferredVersion"]["version"], "v1");
    assert_eq!(group["versions"][1]["groupVersion"], "example.org/v1beta1");
    let resources = get("/apis/example.org/v1");
    assert_eq!(resources["resources"][0]["name"], "widgets");
    assert_eq!(resources["resources"].as_array().map(Vec::len), Some(1));

    let accept = "Accept: application/json;g=apidiscovery.k8s.io;v=v2;as=APIGroupDiscoveryList,\
                  application/json\r\n";
    let all = server.send(Some("admin"), "GET", "/apis", accept, "");
    assert!(all.head.contains("as=apigroupdiscoverylist"));
    let all = all.json();
    let groups = all["items"].as_array().expect("groups");
    let group = |name: &str| {
        groups
            .iter()
            .find(|group| group["metadata"]["name"] == name)
    };
    let group = |name: &str| &group(name).expect("group")["versions"];
    let widget = &group("example.org")[0]["resources"][0];
    assert_eq!(widget["resource"], "widgets");
    assert_eq!(widget["responseKind"]["version"], "v1");
    assert_eq!(widget["scope"], "Namespaced");
    let types = group("apps")[0]["resources"].as_array().expect("types");
    let deployments = types.iter().find(|kind| kind["resource"] == "deployments");
    let subresources = &deployments.expect("Deployments")["subresources"];
    assert_eq!(subresources[0]["subresource"], "status");
    let core = server.send(Some("admin"), "GET", "/api", accept, "").json();
    assert_eq!(core["items"][0]["metadata"]["name"], "");
    // Clients that prefer the older form get it.
    assert_eq!(get("/api")["kind"], "APIVersions");

    let widgets = "/apis/example.org/v1/namespaces/default/widgets";
    let mut events = server.watch(&format!("{widgets}?watch=true"));
    let widget = json!({"metadata": {"name": "a"}, "spec": {"color": "red"}});
    let old = widgets.replace("v1", "v1beta1");
    server.create(&old, &widget);
    let event = events.next().expect("event").expect("read");
    let event: Value = serde_json::from_str(&event).expect("JSON");
    assert_eq!(event["type"], "ADDED");
    assert_eq!(event["object"]["apiVersion"], "example.org/v1");
    let answer = server.get(Some("admin"), &format!("{old}/a"));
    assert!(
        answer
            .head
            .contains("v1beta1 widget is deprecated; use example.org/v1 widget")
    );
    let header = "Content-Type: application/strategic-merge-patch+json\r\n";
    let path = format!("{widgets}/a");
    let answer = server.send(Some("admin"), "PATCH", &path, header, "{}");
    assert_eq!(answer.status, 415);

    let index = get("/openapi/v3");
    let path = index["paths"]["apis/example.org/v1"]["serverRelativeURL"].as_str();
    let document = get(path.expect("path"));
    let schema = &document["components"]["schemas"]["org.example.v1.Widget"];
    assert_eq!(
        schema["properties"]["spec"]["description"],
        "What the user wants"
    );
    assert_eq!(schema["properties"]["kind"]["type"], "string");
    let schema = &get("/openapi/v2")["definitions"]["org.example.v1.Widget"];
    let fields = &schema["properties"]["spec"]["properties"];
    assert_eq!(fields["color"]["type"], "string");
    assert_eq!(fields["any"], json!({}));

    let path = format!("{definitions}/widgets.example.org");
    assert_eq!(server.request(Some("admin"), "DELETE", &path).status, 200);
    let event = events.next().expect("event").expect("read");
    let event: Value = serde_json::from_str(&event).expect("JSON");
    assert_eq!(event["type"], "DELETED");
    assert_eq!(server.get(Some("admin"), widgets).status, 404);
    assert_eq!(server.get(Some("admin"), "/apis/example.org").status, 404);
}

#[test]
fn other_servers_can_add_groups() {
    let setup = Setup::new();
    let server = setup.start();
    let services = "/apis/apiregistration.k8s.io/v1/apiservices";
    let get = |path: &str| server.get(Some("admin"), path).json();
    // The controllers write these.
    let started = Instant::now();
    while get(&format!("{services}/v1.apps"))["spec"]["group"] != "apps" {
        assert!(started.elapsed() < LIMIT, "no entry for a group");
        std::thread::sleep(Duration::from_millis(50));
    }
    let own = get(&format!("{services}/v1."));
    assert_eq!(own["status"]["conditions"][0]["reason"], "Local");
    let configuration =
        "/api/v1/namespaces/kube-system/configmaps/extension-apiserver-authentication";
    while get(configuration)["data"].is_null() {
        assert!(started.elapsed() < LIMIT, "no configuration for servers");
        std::thread::sleep(Duration::from_millis(50));
    }
    let configuration = get(configuration)["data"].clone();
    assert_eq!(
        configuration["requestheader-allowed-names"],
        "[\"front-proxy-client\"]"
    );
    assert_ne!(
        configuration["requestheader-client-ca-file"],
        configuration["client-ca-file"]
    );

    let entry = json!({
        "metadata": {"name": "v1.example.org"},
        "spec": {
            "group": "example.org",
            "version": "v1",
            "groupPriorityMinimum": 1000,
            "versionPriority": 10,
            "service": {"namespace": "default", "name": "missing"},
        },
    });
    server.create(services, &entry);
    assert_eq!(get("/apis/example.org")["versions"][0]["version"], "v1");
    let widgets = "/apis/example.org/v1/namespaces/default/widgets";
    assert_eq!(server.get(Some("admin"), widgets).status, 503);
    assert_eq!(server.get(None, widgets).status, 401);
    // The permissions are checked first.
    assert_eq!(server.get(Some("node"), widgets).status, 403);
    let path = format!("{services}/v1.example.org");
    let started = Instant::now();
    while get(&path)["status"]["conditions"][0]["reason"] != "ServiceNotFound" {
        assert!(started.elapsed() < LIMIT, "no condition");
        std::thread::sleep(Duration::from_millis(50));
    }
    let accept = "Accept: application/json;g=apidiscovery.k8s.io;v=v2;as=APIGroupDiscoveryList\r\n";
    let all = server
        .send(Some("admin"), "GET", "/apis", accept, "")
        .json();
    let mut groups = all["items"].as_array().expect("groups").iter();
    let group = groups.find(|group| group["metadata"]["name"] == "example.org");
    assert_eq!(group.expect("group")["versions"][0]["freshness"], "Stale");
    assert_eq!(server.request(Some("admin"), "DELETE", &path).status, 200);
    assert_eq!(server.get(Some("admin"), widgets).status, 404);
}

#[test]
fn kubectl_gets_tables() {
    let setup = Setup::new();
    let server = setup.start();
    server.create(PODS, &pod("web"));
    let accept = "Accept: application/json;as=Table;v=v1;g=meta.k8s.io,application/json\r\n";
    let list = server.send(Some("admin"), "GET", PODS, accept, "").json();
    assert_eq!(list["kind"], "Table");
    assert_eq!(list["rows"][0]["cells"][0], "web");
    let one = server.send(Some("admin"), "GET", &format!("{PODS}/web"), accept, "");
    // The age can differ.
    assert_eq!(one.json()["rows"][0]["object"], list["rows"][0]["object"]);
}

#[test]
fn watches_follow_the_selected_objects() {
    let setup = Setup::new();
    let server = setup.start();
    server.create(PODS, &pod("web"));
    let list = server.get(Some("admin"), PODS).json();
    let revision = list["metadata"]["resourceVersion"]
        .as_str()
        .expect("revision");

    let mut all = server.watch(&format!("{PODS}?watch=1&resourceVersion={revision}"));
    let mut selected = server.watch(&format!("{PODS}?watch=1&labelSelector=app%3Dweb"));
    let event = next(&mut selected);
    assert_eq!(
        (&event["type"], &event["object"]),
        (&json!("ADDED"), &list["items"][0])
    );

    let merge = "Content-Type: application/merge-patch+json\r\n";
    let path = format!("{PODS}/web");
    let label = |value: &str| {
        let body = json!({"metadata": {"labels": {"app": value}}}).to_string();
        server
            .send(Some("admin"), "PATCH", &path, merge, &body)
            .json()
    };
    let other = label("other");
    let web = label("web");
    server.create(PODS, &pod("ignored"));
    server.request(Some("admin"), "DELETE", &path);

    let types = |lines: &mut Lines, count: usize| -> Vec<(String, String)> {
        (0..count)
            .map(|_| {
                let event = next(lines);
                let name = &event["object"]["metadata"]["name"];
                let text = |value: &Value| value.as_str().expect("text").to_owned();
                (text(&event["type"]), text(name))
            })
            .collect()
    };
    let pairs = |list: &[(&str, &str)]| -> Vec<(String, String)> {
        list.iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    };
    // Objects that no longer match look deleted.
    let event = next(&mut selected);
    assert_eq!(event["type"], "DELETED");
    let revision = &event["object"]["metadata"]["resourceVersion"];
    assert_eq!(revision, &other["metadata"]["resourceVersion"]);
    let event = next(&mut selected);
    assert_eq!((&event["type"], &event["object"]), (&json!("ADDED"), &web));
    assert_eq!(types(&mut selected, 1), pairs(&[("DELETED", "web")]));
    let expected = [
        ("MODIFIED", "web"),
        ("MODIFIED", "web"),
        ("ADDED", "ignored"),
        ("DELETED", "web"),
    ];
    assert_eq!(types(&mut all, 4), pairs(&expected));

    // The time limit ends the stream properly.
    let mut short = server.watch(&format!(
        "{PODS}?watch=1&timeoutSeconds=1&labelSelector=none"
    ));
    assert!(short.next().is_none());
}

#[test]
fn controllers_act_on_changes() {
    let setup = Setup::new();
    let server = setup.start();
    let deployment = json!({
        "metadata": {"name": "web"},
        "spec": {
            "replicas": 2,
            "selector": {"matchLabels": {"app": "web"}},
            "template": {"metadata": {"labels": {"app": "web"}}, "spec": pod("web")["spec"]},
        },
    });
    let path = "/apis/apps/v1/namespaces/default/deployments";
    let mut watch = server.watch(&format!("{PODS}?watch=1"));
    assert_eq!(server.create(path, &deployment).status, 201);
    for expected in ["ADDED", "ADDED"] {
        assert_eq!(next(&mut watch)["type"], expected);
    }
    // Deletion of the deployment also deletes the pods.
    let path = format!("{path}/web");
    assert_eq!(server.request(Some("admin"), "DELETE", &path).status, 200);
    for expected in ["DELETED", "DELETED"] {
        assert_eq!(next(&mut watch)["type"], expected);
    }
}

#[test]
fn reset_deletes_only_the_state_of_kubelik() {
    let setup = Setup::new();
    let reset = |arguments: &[&str]| {
        let Output {
            status,
            stdout,
            stderr,
        } = Command::new(env!("CARGO_BIN_EXE_kbk"))
            .env_clear()
            .env("HOME", setup.dir.path())
            .args(["reset", "--data-dir"])
            .arg(setup.data_dir())
            .args(arguments)
            .output()
            .expect("run reset");
        let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
        (status.code(), text(stdout), text(stderr))
    };
    // Another program can have a directory with the same name.
    fs::create_dir_all(setup.data_dir().join("pki")).expect("create directory");
    let (code, _, log) = reset(&["--yes"]);
    assert_eq!(code, Some(1));
    assert!(
        log.contains("does not contain the state of kubelik"),
        "{log}"
    );
    assert!(setup.data_dir().join("pki").exists());
    fs::remove_dir_all(setup.data_dir()).expect("remove directory");
    assert_eq!(reset(&["--yes"]).0, Some(0), "there is nothing to delete");

    let server = setup.start();
    let (code, _, log) = reset(&["--yes"]);
    assert_eq!(code, Some(1));
    assert!(log.contains("in use by another process"), "{log}");
    assert_eq!(server.get(None, "/readyz").status, 200);
    drop(server);

    let (code, _, log) = reset(&[]);
    assert_eq!(code, Some(1));
    assert!(log.contains("repeat the command with --yes"), "{log}");
    let own_file = setup.data_dir().join("notes.txt");
    fs::write(&own_file, "important").expect("write file");
    let (code, output, log) = reset(&["--yes"]);
    assert_eq!(code, Some(0), "{log}");
    assert!(output.contains("notes.txt"), "{output}");
    let entries = fs::read_dir(setup.data_dir()).expect("list directory");
    let paths: Vec<_> = entries.map(|entry| entry.expect("entry").path()).collect();
    assert_eq!(paths, std::slice::from_ref(&own_file));

    fs::remove_file(own_file).expect("remove file");
    drop(setup.start());
    assert_eq!(reset(&["--yes"]).0, Some(0));
    assert!(!setup.data_dir().exists());
}

#[test]
fn requests_for_containers_are_checked() {
    let setup = Setup::new();
    let server = setup.start();
    server.create(PODS, &pod("web"));
    for (method, path, status) in [
        ("GET", "missing/log", 404),
        ("POST", "web/log", 405),
        ("DELETE", "web/exec", 405),
        // Development builds have no container runtime.
        ("GET", "web/log", 503),
        ("GET", "web/exec?command=true&stdout=true", 503),
        ("GET", "web/other", 404),
        ("GET", "web/log/other", 404),
        ("GET", "missing/proxy/", 404),
        ("POST", "ftp:web:21/proxy/", 400),
        // The Pod has no address.
        ("GET", "web/proxy", 400),
        ("PATCH", "http:web:80/proxy/a//b?c=d", 400),
    ] {
        let response = server.request(Some("admin"), method, &format!("{PODS}/{path}"));
        assert_eq!(response.status, status, "{method} {path}");
        assert_eq!(response.json()["kind"], "Status");
    }
    let services = "/api/v1/namespaces/default/services";
    let service = json!({"metadata": {"name": "web"}, "spec": {"ports": [{"port": 80}]}});
    assert_eq!(server.create(services, &service).status, 201);
    for (path, status) in [
        ("missing/proxy/", 404),
        ("web/proxy/", 503),
        ("web/log", 404),
        ("ftp:web:21/proxy/", 400),
    ] {
        let response = server.request(Some("admin"), "GET", &format!("{services}/{path}"));
        assert_eq!(response.status, status, "{path}");
    }
    let response = server.request(Some("node"), "GET", &format!("{PODS}/web/log"));
    assert_eq!(response.status, 403);
}

#[test]
fn tokens_identify_service_accounts() {
    let setup = Setup::new();
    let server = setup.start();
    let account = json!({"metadata": {"name": "builder"}});
    let accounts = "/api/v1/namespaces/default/serviceaccounts";
    assert_eq!(server.create(accounts, &account).status, 201);
    let request_token = |request: Value| {
        let path = format!("{accounts}/builder/token");
        server.create(&path, &request)
    };
    let bearer = |token: &str| format!("{JSON}Authorization: Bearer {token}\r\n");

    let answer = request_token(json!({}));
    assert_eq!(answer.status, 201, "{}", answer.body);
    let answer = answer.json();
    assert_eq!(answer["spec"]["expirationSeconds"], 3600);
    let tried = server.create(&format!("{accounts}/builder/token?dryRun=All"), &json!({}));
    assert_eq!(
        (tried.status, &tried.json()["status"]["token"]),
        (201, &json!(""))
    );
    let token = answer["status"]["token"]
        .as_str()
        .expect("token")
        .to_owned();

    let reviews = "/apis/authentication.k8s.io/v1";
    let who = format!("{reviews}/selfsubjectreviews");
    let user = "system:serviceaccount:default:builder";
    let response = server.send(None, "POST", &who, &bearer(&token), "{}");
    assert_eq!(response.status, 201, "{}", response.body);
    let info = response.json()["status"]["userInfo"].clone();
    assert_eq!(info["username"], user);
    assert_eq!(info["groups"][1], "system:serviceaccounts:default");

    // Other programs can check the token with the published key.
    let configuration = server.send(
        None,
        "GET",
        "/.well-known/openid-configuration",
        &bearer(&token),
        "",
    );
    let issuer = "https://kubernetes.default.svc.cluster.local";
    assert_eq!(configuration.json()["issuer"], issuer);
    let path = configuration.json()["jwks_uri"]
        .as_str()
        .and_then(|address| address.strip_prefix(issuer))
        .expect("address")
        .to_owned();
    let keys = server.send(None, "GET", &path, &bearer(&token), "").json();
    let decode = |text: &str| URL_SAFE_NO_PAD.decode(text).expect("Base64");
    let coordinate = |name: &str| decode(keys["keys"][0][name].as_str().expect("coordinate"));
    let point = [vec![4], coordinate("x"), coordinate("y")].concat();
    let (message, signature) = token.rsplit_once('.').expect("signature");
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point)
        .verify(message.as_bytes(), &decode(signature))
        .expect("the key fits");
    let header: Value =
        serde_json::from_slice(&decode(message.split_once('.').expect("header").0)).expect("JSON");
    assert_eq!(header["kid"], keys["keys"][0]["kid"]);
    assert_eq!(server.get(None, &path).status, 401);

    // A token gives access to discovery, and a broken one not even to public paths.
    for (token, path, status) in [
        (token.as_str(), "/api", 200),
        (&token, "/api/v1/pods", 403),
        (&token, "/version", 200),
        ("broken", "/api", 401),
        ("broken", "/version", 401),
    ] {
        let response = server.send(None, "GET", path, &bearer(token), "");
        assert_eq!(response.status, status, "{path}");
    }
    // The client certificate counts if there are both.
    let response = server.send(Some("admin"), "POST", &who, &bearer(&token), "{}");
    let info = response.json()["status"]["userInfo"].clone();
    assert_eq!(info["username"], "kubelik-admin");

    let review = |token: &str, audiences: Value| {
        let spec = json!({"token": token, "audiences": audiences});
        let path = format!("{reviews}/tokenreviews");
        server.create(&path, &json!({"spec": spec})).json()["status"].clone()
    };
    assert_eq!(review(&token, json!([]))["user"]["username"], user);
    assert!(review(&token, json!(["vault"]))["authenticated"].is_null());
    let other = request_token(json!({"spec": {"audiences": ["vault"]}})).json();
    let other = other["status"]["token"].as_str().expect("token");
    assert_eq!(review(other, json!(["vault"]))["authenticated"], true);
    let response = server.send(None, "GET", "/api", &bearer(other), "");
    assert_eq!(response.status, 401);

    for (spec, status) in [
        (json!({"expirationSeconds": 60}), 422),
        (
            json!({"boundObjectRef": {"kind": "Service", "name": "web"}}),
            422,
        ),
        (
            json!({"boundObjectRef": {"kind": "Pod", "name": "web"}}),
            404,
        ),
    ] {
        assert_eq!(request_token(json!({"spec": spec})).status, status);
    }

    // The token of a Pod says where it runs.
    let node = json!({"metadata": {"name": "worker"}});
    let node = server.create("/api/v1/nodes", &node).json();
    let mut web = pod("bound");
    web["spec"]["serviceAccountName"] = "builder".into();
    web["spec"]["nodeName"] = "worker".into();
    let response = server.create(PODS, &web);
    assert_eq!(response.status, 201, "{}", response.body);
    let reference = json!({"kind": "Pod", "apiVersion": "v1", "name": "bound"});
    let bound = request_token(json!({"spec": {"boundObjectRef": reference}})).json();
    let bound = bound["status"]["token"].as_str().expect("token");
    let extra = review(bound, json!([]))["user"]["extra"].clone();
    let key = |name: &str| extra[format!("authentication.kubernetes.io/{name}")][0].clone();
    assert_eq!(key("node-name"), "worker");
    assert_eq!(key("node-uid"), node["metadata"]["uid"]);

    // Deleting the bound object or the account ends a token.
    let secrets = "/api/v1/namespaces/default/secrets";
    let secret = json!({"metadata": {"name": "session"}});
    assert_eq!(server.create(secrets, &secret).status, 201);
    let reference = json!({"kind": "Secret", "apiVersion": "v1", "name": "session"});
    let bound = request_token(json!({"spec": {"boundObjectRef": reference}})).json();
    let bound = bound["status"]["token"].as_str().expect("token");
    for (token, path) in [
        (bound, format!("{secrets}/session")),
        (&token, format!("{accounts}/builder")),
    ] {
        let headers = bearer(token);
        assert_eq!(server.send(None, "GET", "/api", &headers, "").status, 200);
        assert_eq!(server.request(Some("admin"), "DELETE", &path).status, 200);
        assert_eq!(server.send(None, "GET", "/api", &headers, "").status, 401);
    }
}

#[test]
fn roles_decide_what_users_can_do() {
    let setup = Setup::new();
    let server = setup.start();
    let rbac = "/apis/rbac.authorization.k8s.io/v1";
    let roles = format!("{rbac}/namespaces/default/roles");
    let bindings = format!("{rbac}/namespaces/default/rolebindings");
    let as_user = |user: &str, method: &str, path: &str, body: &str| {
        let headers = format!("{JSON}Impersonate-User: {user}\r\n");
        server.send(Some("admin"), method, path, &headers, body)
    };
    let status = |user: &str, method: &str, path: &str| as_user(user, method, path, "{}").status;
    let role = |name: &str, resources: Value, verbs: Value| {
        let rule = json!({"apiGroups": [""], "resources": resources, "verbs": verbs});
        json!({"metadata": {"name": name}, "rules": [rule]})
    };
    let binding = |name: &str, kind: &str, role: &str, user: &str| {
        json!({
            "metadata": {"name": name},
            "roleRef": {"kind": kind, "name": role},
            "subjects": [{"kind": "User", "name": user}],
        })
    };

    let response = as_user("jane", "GET", PODS, "");
    assert_eq!(response.status, 403);
    let message = "pods is forbidden: User \"jane\" cannot list resource \"pods\" in API group \
                   \"\" in the namespace \"default\"";
    assert_eq!(response.json()["message"], message);
    let reader = role(
        "reader",
        json!(["pods", "pods/exec"]),
        json!(["get", "list"]),
    );
    assert_eq!(server.create(&roles, &reader).status, 201);
    let jane = binding("jane", "Role", "reader", "jane");
    assert_eq!(server.create(&bindings, &jane).status, 201);
    for (method, path, expected) in [
        ("GET", PODS.to_owned(), 200),
        ("GET", format!("{PODS}?watch=true&timeoutSeconds=1"), 403),
        ("GET", format!("{PODS}/web"), 404),
        ("GET", format!("{PODS}/web/log"), 403),
        // Reading is not enough to run commands.
        ("GET", format!("{PODS}/web/exec?command=id"), 403),
        ("DELETE", format!("{PODS}/web"), 403),
        ("DELETE", PODS.to_owned(), 403),
        ("POST", PODS.to_owned(), 403),
        ("GET", "/api/v1/pods".to_owned(), 403),
        ("GET", "/api/v1/namespaces/kube-system/pods".to_owned(), 403),
        ("GET", "/api/v1/namespaces/default/secrets".to_owned(), 403),
        ("GET", "/api".to_owned(), 200),
        ("GET", "/version".to_owned(), 200),
        ("GET", "/other".to_owned(), 403),
    ] {
        assert_eq!(status("jane", method, &path), expected, "{method} {path}");
    }

    // Administrators of a namespace cannot give away more than they have.
    let admin = binding("sam", "ClusterRole", "admin", "sam");
    assert_eq!(server.create(&bindings, &admin).status, 201);
    let deadline = Instant::now() + LIMIT;
    while status("sam", "GET", &roles) != 200 {
        assert!(Instant::now() < deadline, "the role admin has no rules");
        std::thread::sleep(Duration::from_millis(20));
    }
    let post = |path: &str, body: &Value| as_user("sam", "POST", path, &body.to_string()).status;
    let writer = role("writer", json!(["pods"]), json!(["get", "create"]));
    assert_eq!(post(&roles, &writer), 201);
    assert_eq!(
        post(&roles, &role("nodes", json!(["nodes"]), json!(["get"]))),
        403
    );
    assert_eq!(
        post(&roles, &role("all", json!(["pods"]), json!(["*"]))),
        403
    );
    assert_eq!(post(&bindings, &binding("a", "Role", "writer", "kim")), 201);
    assert_eq!(
        post(
            &bindings,
            &binding("b", "ClusterRole", "cluster-admin", "sam")
        ),
        403
    );
    assert_eq!(
        post(&bindings, &binding("c", "ClusterRole", "view", "kim")),
        201
    );
    let more = json!({"rules": [{"apiGroups": ["*"], "resources": ["*"], "verbs": ["*"]}]});
    let headers = "Content-Type: application/merge-patch+json\r\nImpersonate-User: sam\r\n";
    let path = format!("{roles}/writer");
    let response = server.send(Some("admin"), "PATCH", &path, headers, &more.to_string());
    assert_eq!(response.status, 403, "{}", response.body);

    // Acting for others is a permission as well, and takes away all others.
    let headers = "Impersonate-User: jane\r\n";
    let response = server.send(Some("node"), "GET", "/api", headers, "");
    assert_eq!(response.status, 403, "{}", response.body);
    assert_eq!(
        server.send(None, "GET", "/version", headers, "").status,
        401
    );
    let headers = "Impersonate-Group: system:masters\r\n";
    assert_eq!(
        server.send(Some("admin"), "GET", PODS, headers, "").status,
        400
    );
    let headers = "Impersonate-User: jane\r\nImpersonate-Extra-scopes: view\r\n";
    assert_eq!(
        server.send(Some("admin"), "GET", PODS, headers, "").status,
        400
    );

    let reviews = "/apis/authorization.k8s.io/v1";
    let ask = |user: &str, verb: &str, namespace: &str| {
        let attributes = json!({"verb": verb, "resource": "pods", "namespace": namespace});
        let review = json!({"spec": {"resourceAttributes": attributes}}).to_string();
        let path = format!("{reviews}/selfsubjectaccessreviews");
        as_user(user, "POST", &path, &review).json()["status"]["allowed"].clone()
    };
    assert_eq!(ask("jane", "list", "default"), true);
    assert_eq!(ask("jane", "list", "kube-system"), false);
    assert_eq!(ask("jane", "create", "default"), false);
    let attributes = json!({"verb": "list", "resource": "pods", "namespace": "default"});
    let review = json!({"spec": {"user": "jane", "resourceAttributes": attributes}});
    let path = format!("{reviews}/subjectaccessreviews");
    assert_eq!(
        server.create(&path, &review).json()["status"]["allowed"],
        true
    );
    assert_eq!(post(&path, &review), 403);
    let local = |namespace: &str| {
        let path = format!("{reviews}/namespaces/{namespace}/localsubjectaccessreviews");
        post(&path, &review)
    };
    assert_eq!(local("default"), 201);
    assert_eq!(local("kube-system"), 403);
    let review = json!({"spec": {"namespace": "default"}}).to_string();
    let path = format!("{reviews}/selfsubjectrulesreviews");
    let rules = as_user("jane", "POST", &path, &review).json()["status"].clone();
    let rules = rules["resourceRules"].as_array().expect("rules").clone();
    assert!(rules.iter().any(|rule| rule["resources"][0] == "pods"));

    // Changes count at once.
    let path = format!("{bindings}/jane");
    assert_eq!(server.request(Some("admin"), "DELETE", &path).status, 200);
    assert_eq!(status("jane", "GET", PODS), 403);
}

#[test]
fn evictions_respect_budgets() {
    let setup = Setup::new();
    let server = setup.start();
    let mut protected = pod("web");
    protected["metadata"]["labels"] = json!({"app": "web"});
    assert_eq!(server.create(PODS, &protected).status, 201);
    let budgets = "/apis/policy/v1/namespaces/default/poddisruptionbudgets";
    let budget = json!({
        "metadata": {"name": "web"},
        "spec": {"minAvailable": 1, "selector": {"matchLabels": {"app": "web"}}},
    });
    assert_eq!(server.create(budgets, &budget).status, 201);
    let set_status = |path: &str, status: &Value| {
        let headers = "Content-Type: application/merge-patch+json\r\n";
        let body = json!({"status": status}).to_string();
        let path = format!("{path}/web/status");
        assert_eq!(
            server
                .send(Some("admin"), "PATCH", &path, headers, &body)
                .status,
            200
        );
    };
    let ready = json!([{"type": "Ready", "status": "True"}]);
    set_status(PODS, &json!({"phase": "Running", "conditions": ready}));
    let budget = format!("{budgets}/web");
    let healthy = || server.get(Some("admin"), &budget).json()["status"]["currentHealthy"].clone();
    let end = Instant::now() + LIMIT;
    while healthy() != 1 {
        assert!(Instant::now() < end, "the budget is not updated");
        std::thread::sleep(Duration::from_millis(20));
    }
    let path = format!("{PODS}/web/eviction");
    let evict = || {
        server.create(
            &path,
            &json!({"kind": "Eviction", "metadata": {"name": "web"}}),
        )
    };
    let refused = evict();
    assert_eq!(refused.status, 429);
    assert_eq!(
        refused.json()["details"]["causes"][0]["reason"],
        "DisruptionBudget"
    );

    // A deletion that is refused does not use up the budget.
    let merge = "Content-Type: application/merge-patch+json\r\n";
    let body = json!({"spec": {"minAvailable": 0}}).to_string();
    let changed = server.send(Some("admin"), "PATCH", &budget, merge, &body);
    assert_eq!(changed.status, 200);
    let get_status = || server.get(Some("admin"), &budget).json()["status"].clone();
    while get_status()["disruptionsAllowed"] != 1 {
        assert!(Instant::now() < end, "the budget is not updated");
        std::thread::sleep(Duration::from_millis(20));
    }
    let group = "/apis/admissionregistration.k8s.io/v1";
    let policy = json!({"metadata": {"name": "keep"}, "spec": {
        "matchConstraints": {"resourceRules": [{
            "operations": ["DELETE"],
            "apiGroups": [""],
            "apiVersions": ["v1"],
            "resources": ["pods"],
        }]},
        "validations": [{"expression": "false", "message": "keep it"}],
    }});
    let path_of = |plural: &str| format!("{group}/{plural}");
    let policies = path_of("validatingadmissionpolicies");
    assert_eq!(server.create(&policies, &policy).status, 201);
    let binding = json!({
        "metadata": {"name": "keep"},
        "spec": {"policyName": "keep", "validationActions": ["Deny"]},
    });
    let bindings = path_of("validatingadmissionpolicybindings");
    assert_eq!(server.create(&bindings, &binding).status, 201);
    let refused = evict();
    assert!(refused.body.contains("keep it"), "{}", refused.body);
    assert_eq!(get_status()["disruptedPods"], Value::Null);
    let deleted = server.request(Some("admin"), "DELETE", &format!("{bindings}/keep"));
    assert_eq!(deleted.status, 200);
    assert_eq!(evict().status, 201);
}

#[test]
fn workloads_have_a_scale() {
    let setup = Setup::new();
    let server = setup.start();
    let sets = "/apis/apps/v1/namespaces/default/replicasets";
    let template = json!({
        "metadata": {"labels": {"app": "web"}},
        "spec": {"containers": [{"name": "main", "image": "nginx"}]},
    });
    let set = json!({
        "metadata": {"name": "web"},
        "spec": {"replicas": 0, "selector": {"matchLabels": {"app": "web"}}, "template": template},
    });
    assert_eq!(server.create(sets, &set).status, 201);
    let path = format!("{sets}/web/scale");
    let send = |method: &str, headers: &str, body: &Value| {
        server.send(Some("admin"), method, &path, headers, &body.to_string())
    };
    let mut scale = server.get(Some("admin"), &path).json();
    assert_eq!(
        (&scale["kind"], &scale["spec"]["replicas"]),
        (&json!("Scale"), &json!(0))
    );
    assert_eq!(scale["status"]["selector"], "app=web");
    let patch = "Content-Type: application/merge-patch+json\r\n";
    let patched = send("PATCH", patch, &json!({"spec": {"replicas": 1}}));
    assert_eq!(patched.json()["spec"]["replicas"], 1);
    // The first answer is too old now.
    scale["spec"]["replicas"] = 2.into();
    assert_eq!(send("PUT", JSON, &scale).status, 409);
    scale["metadata"]["resourceVersion"] = Value::Null;
    assert_eq!(send("PUT", JSON, &scale).status, 200);
    scale["spec"]["replicas"] = (-1).into();
    assert_eq!(send("PUT", JSON, &scale).status, 422);
    let current = server.get(Some("admin"), &format!("{sets}/web")).json();
    assert_eq!(current["spec"]["replicas"], 2);
}

#[test]
fn the_server_describes_its_state() {
    let setup = Setup::new();
    let server = setup.start();
    let ask = |arguments: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kbk"));
        command.env_clear().arg("status").args(arguments);
        command.arg("--data-dir").arg(setup.data_dir());
        command.output().expect("run kbk status")
    };
    // The controllers need a moment for their first pass.
    let start = Instant::now();
    let mut output = ask(&["--json"]);
    while !output.status.success() && start.elapsed() < LIMIT {
        std::thread::sleep(Duration::from_millis(50));
        output = ask(&["--json"]);
    }
    let status: Value = serde_json::from_slice(&output.stdout).expect("JSON");
    assert_eq!(status["state"], "ok", "{status}");
    assert_eq!(status["components"][1]["name"], "snapshots");
    assert_eq!(status["components"][2]["name"], "certificates");
    assert_eq!(status["components"][3]["name"], "updates");
    assert_eq!(status["components"][4]["name"], "controllers");
    // This build has no container runtime.
    assert_eq!(status["components"][5]["state"], "disabled");
    assert_eq!(status["addons"][0]["state"], "disabled");
    let text = String::from_utf8(ask(&[]).stdout).expect("text");
    assert!(text.contains("\ndatastore     ok "), "{text}");

    // Others must not learn how the cluster is doing.
    for path in ["/kubelik/v1/status", "/metrics"] {
        assert_eq!(server.get(None, path).status, 401, "{path}");
    }
    server.get(Some("admin"), PODS);
    server.get(Some("admin"), "/api/v1/namespaces/default/pods/web/other");
    let metrics = server.get(Some("admin"), "/metrics").body;
    let pods = "group=\"\",version=\"v1\",resource=\"pods\"";
    for line in [
        "kubelik_component_healthy{component=\"controllers\"} 1".to_owned(),
        format!("apiserver_request_total{{verb=\"LIST\",{pods},subresource=\"\",code=\"200\"}} 1"),
        format!(
            "apiserver_request_total{{verb=\"GET\",{pods},subresource=\"other\",code=\"404\"}} 1"
        ),
    ] {
        assert!(
            metrics.lines().any(|other| other == line),
            "{line}\n{metrics}"
        );
    }

    drop(server);
    let output = ask(&[]);
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(error.contains("does not run"), "{error}");
}

#[test]
fn log_messages_can_be_json() {
    let setup = Setup::new();
    // A server that cannot start still logs before.
    let taken = TcpListener::bind((setup.address.as_str(), PORT)).expect("bind");
    let (code, log) = setup.fail(&["--log-format", "json"]);
    drop(taken);
    assert_eq!(code, Some(1));
    let line = log.lines().next().expect("a message");
    let message: Value = serde_json::from_str(line).expect("JSON");
    assert_eq!(message["level"], "INFO");
    assert_eq!(message["target"], "kubelik::server");
    let text = message["message"].as_str().expect("message");
    assert!(text.starts_with("issued certificates"), "{text}");
}

#[test]
fn objects_can_be_applied() {
    const APPLY: &str = "Content-Type: application/apply-patch+yaml\r\n";
    const MERGE: &str = "Content-Type: application/merge-patch+json\r\n";
    let setup = Setup::new();
    let server = setup.start();
    let path = "/api/v1/namespaces/default/configmaps/web";
    let map = |value: &str| {
        json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": "web"},
            "data": {"a": value},
        })
        .to_string()
    };
    let send = |parameters: &str, headers: &str, body: &str| {
        let path = format!("{path}?{parameters}");
        server.send(Some("admin"), "PATCH", &path, headers, body)
    };
    assert_eq!(send("fieldManager=one", APPLY, &map("1")).status, 201);
    assert_eq!(send("fieldManager=one", APPLY, &map("2")).status, 200);
    let conflict = send("fieldManager=two", APPLY, &map("3"));
    assert_eq!(conflict.status, 409);
    let field = &conflict.json()["details"]["causes"][0]["field"];
    assert_eq!(field, ".data.a");
    let forced = send("fieldManager=two&force=true", APPLY, &map("3")).json();
    assert_eq!(forced["data"]["a"], "3");
    let entry = &forced["metadata"]["managedFields"][0];
    assert_eq!(entry["manager"], "two");
    assert_eq!(entry["fieldsV1"], json!({"f:data": {"f:a": {}}}));
    let yaml = "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: web}\ndata:\n  a: \"3\"\n";
    assert_eq!(send("fieldManager=two", APPLY, yaml).status, 200);
    assert_eq!(send("force=true", MERGE, &map("4")).status, 422);
    let long = format!("fieldManager={}", "a".repeat(129));
    assert_eq!(send(&long, MERGE, &map("4")).status, 422);
    // Without a name, the program counts.
    let headers = format!("{MERGE}User-Agent: tool/1.0 (linux)\r\n");
    let patched = send("", &headers, &map("4")).json();
    assert_eq!(patched["metadata"]["managedFields"][0]["manager"], "tool");

    // Permission to change objects is not enough to create them.
    let roles = "/apis/rbac.authorization.k8s.io/v1/namespaces/default";
    let rule = json!({"apiGroups": [""], "resources": ["configmaps"], "verbs": ["patch"]});
    let role = json!({"metadata": {"name": "patch"}, "rules": [rule]});
    server.create(&format!("{roles}/roles"), &role);
    let binding = json!({
        "metadata": {"name": "patch"},
        "roleRef": {"kind": "Role", "name": "patch"},
        "subjects": [{"kind": "User", "name": "jane"}],
    });
    server.create(&format!("{roles}/rolebindings"), &binding);
    let jane = format!("{APPLY}Impersonate-User: jane\r\n");
    let force = "fieldManager=jane&force=true";
    assert_eq!(send(force, &jane, &map("5")).status, 200);
    let other = path.replace("web", "other");
    let body = map("5").replace("web", "other");
    let path = format!("{other}?{force}");
    let refused = server.send(Some("admin"), "PATCH", &path, &jane, &body);
    assert_eq!(refused.status, 403);
    assert!(
        refused.json()["message"]
            .as_str()
            .expect("message")
            .contains("cannot create")
    );
}

#[test]
fn a_backup_restores_the_whole_cluster() {
    let setup = Setup::new();
    let (code, _, error) = kbk(&setup, &["backup"]);
    assert_eq!(code, Some(1));
    assert!(
        error.contains("does not contain the state of kubelik"),
        "{error}"
    );

    let server = setup.start();
    assert_eq!(server.create(PODS, &pod("before")).status, 201);
    let secrets = "/api/v1/namespaces/default/secrets";
    let secret = json!({"metadata": {"name": "s"}, "stringData": {"key": "value"}});
    assert_eq!(server.create(secrets, &secret).status, 201);
    let (code, output, error) = kbk(&setup, &["backup", "saved.tar"]);
    assert_eq!(code, Some(0), "{error}");
    assert!(output.contains("saved.tar"), "{output}");
    let file = setup.dir.path().join("saved.tar");
    let mode = fs::metadata(&file).expect("metadata").permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "it contains private keys");
    let (code, _, error) = kbk(&setup, &["backup", "saved.tar"]);
    assert_eq!(code, Some(1));
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(server.create(PODS, &pod("after")).status, 201);
    let (code, _, error) = kbk(&setup, &["restore", "saved.tar"]);
    assert_eq!(code, Some(1));
    assert!(error.contains("stop it first"), "{error}");
    server.signal("TERM");
    assert_eq!(server.wait().0, Some(0));
    let authority = fs::read(setup.data_dir().join("pki/ca.crt")).expect("read");

    // Another machine has another authority at first.
    fs::remove_dir_all(setup.data_dir()).expect("remove");
    drop(setup.start());
    let (code, output, error) = kbk(&setup, &["restore", "saved.tar"]);
    assert_eq!(code, Some(0), "{error}");
    for name in ["pki.replaced-1", "kubelik.db.replaced-1"] {
        assert!(output.contains(name), "{output}");
        assert!(setup.data_dir().join(name).exists());
    }
    assert!(!setup.data_dir().join("restore.partial").exists());
    let restored = fs::read(setup.data_dir().join("pki/ca.crt")).expect("read");
    assert_eq!(restored, authority);
    let server = setup.start();
    let names = |name: &str| server.get(Some("admin"), &format!("{PODS}/{name}")).status;
    assert_eq!((names("before"), names("after")), (200, 404));
    let secret = server.get(Some("admin"), &format!("{secrets}/s"));
    assert_eq!(secret.status, 200, "the backup contains its key");
    drop(server);
    assert_eq!(kbk(&setup, &["reset", "--yes"]).0, Some(0));
    assert!(!setup.data_dir().exists());
}

#[test]
fn only_complete_backups_are_restored() {
    let setup = Setup::new();
    let server = setup.start();
    assert_eq!(server.create(PODS, &pod("web")).status, 201);
    let mut output = kbk(&setup, &["backup", "good.tar"]);
    assert_eq!(output.0, Some(0));
    drop(server);
    let good = fs::read(setup.dir.path().join("good.tar")).expect("read");
    let mut damaged = good.clone();
    // The datastore is the last part.
    let middle = good.len() - 8 * 4096;
    damaged[middle..middle + 4096].fill(0xa5);
    for (name, contents) in [
        ("short.tar", &good[..good.len() / 2]),
        ("damaged.tar", &damaged),
        ("text.tar", b"something else"),
        ("empty.tar", b""),
    ] {
        fs::write(setup.dir.path().join(name), contents).expect("write");
        output = kbk(&setup, &["restore", name]);
        assert_eq!(output.0, Some(1), "{name}: {}", output.1);
    }
    assert!(!setup.data_dir().join("pki.replaced-1").exists());
    let server = setup.start();
    assert_eq!(
        server.get(Some("admin"), &format!("{PODS}/web")).status,
        200
    );
}

#[test]
fn a_damaged_datastore_is_replaced_at_the_next_start() {
    let setup = Setup::new();
    let server = setup.start();
    // More than SQLite keeps in memory.
    for number in 0..50 {
        let mut pod = pod(&format!("web-{number}"));
        pod["metadata"]["annotations"] = json!({"note": "a".repeat(100_000)});
        assert_eq!(server.create(PODS, &pod).status, 201);
    }
    let database = setup.data_dir().join("kubelik.db");
    server.signal("TERM");
    assert_eq!(server.wait().0, Some(0));
    let store = kubelik::datastore::Store::open(&database).expect("open");
    let directory = setup.data_dir().join("snapshots");
    fs::create_dir_all(&directory).expect("create directory");
    let revision = store.revision();
    store
        .snapshot(&directory.join(format!("20260101T000000Z-{revision}.db")))
        .expect("snapshot");
    drop(store);

    let server = setup.start();
    // Something else writes to the file.
    let file = fs::OpenOptions::new().write(true).open(&database);
    let mut file = file.expect("open");
    let length = file.metadata().expect("metadata").len();
    file.write_all(&vec![0xa5; length as usize])
        .expect("damage");
    // The controllers read regularly.
    let (code, log) = server.wait();
    assert_eq!(code, Some(1), "{log}");
    assert!(log.contains("the datastore is damaged"), "{log}");

    let server = setup.start();
    let path = format!("{PODS}/web-49");
    assert_eq!(server.get(Some("admin"), &path).status, 200);
    let (_, status, _) = kbk(&setup, &["status"]);
    assert!(
        status.contains("continued with the snapshot of 2026-01-01T00:00:00Z"),
        "{status}"
    );
}

fn log_changes(setup: &Setup) {
    let config = setup.dir.path().join(".config/kubelik");
    fs::create_dir_all(&config).expect("create directory");
    let content = r#"{"schemaVersion": 1, "auditLog": "changes"}"#;
    fs::write(config.join("config.json"), content).expect("write");
}

/// A configuration with one webhook.
fn hook(name: &str, url: &str, changes: &Value) -> Value {
    let mut hook = json!({
        "name": format!("{name}.example.org"),
        "sideEffects": "None",
        "admissionReviewVersions": ["v1"],
        "clientConfig": {"url": url},
    });
    for (key, value) in changes.as_object().expect("object") {
        hook[key] = value.clone();
    }
    json!({"metadata": {"name": name}, "webhooks": [hook]})
}

const HOOKS: &str = "/apis/admissionregistration.k8s.io/v1/validatingwebhookconfigurations";

#[test]
fn a_client_cannot_hide_a_change() {
    let setup = Setup::new();
    log_changes(&setup);
    let server = setup.start();
    // It accepts connections, but does not answer.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("https://{}/", listener.local_addr().expect("address"));
    let slow = json!({
        "failurePolicy": "Ignore",
        "timeoutSeconds": 2,
        // Not the ConfigMap that a controller creates when the server starts.
        "objectSelector": {"matchLabels": {"app": "ghost"}},
        "rules": [{
            "operations": ["CREATE"],
            "apiGroups": [""],
            "apiVersions": ["v1"],
            "resources": ["configmaps"],
        }],
    });
    assert_eq!(server.create(HOOKS, &hook("slow", &url, &slow)).status, 201);
    let maps = "/api/v1/namespaces/default/configmaps";
    let body = json!({"metadata": {"name": "ghost", "labels": {"app": "ghost"}}}).to_string();
    let mut connection = server.connect(Some((server.pki.as_path(), "admin")));
    let length = body.len();
    write!(
        connection,
        "POST {maps} HTTP/1.1\r\nHost: test\r\nContent-Length: {length}\r\n{JSON}\r\n{body}"
    )
    .expect("send");
    connection.flush().expect("flush");
    listener.accept().expect("question");
    drop(connection);
    let log = setup.data_dir().join("audit/audit.log");
    let end = Instant::now() + LIMIT;
    while !fs::read_to_string(&log).expect("read").contains("ghost") {
        assert!(Instant::now() < end, "the change is not in the log");
        std::thread::sleep(Duration::from_millis(50));
    }
    let path = format!("{maps}/ghost");
    assert_eq!(server.get(Some("admin"), &path).status, 200);
}

#[test]
fn deletions_have_warnings() {
    let setup = Setup::new();
    let server = setup.start();
    let group = "/apis/admissionregistration.k8s.io/v1";
    let policy = json!({"metadata": {"name": "keep"}, "spec": {
        "matchConstraints": {"resourceRules": [{
            "operations": ["DELETE"],
            "apiGroups": [""],
            "apiVersions": ["v1"],
            "resources": ["configmaps", "pods"],
        }]},
        "validations": [{"expression": "false", "message": "somebody needs this"}],
    }});
    let path = format!("{group}/validatingadmissionpolicies");
    assert_eq!(server.create(&path, &policy).status, 201);
    let binding = json!({
        "metadata": {"name": "keep"},
        "spec": {"policyName": "keep", "validationActions": ["Warn"]},
    });
    let path = format!("{group}/validatingadmissionpolicybindings");
    assert_eq!(server.create(&path, &binding).status, 201);
    let maps = "/api/v1/namespaces/default/configmaps";
    let map = json!({"metadata": {"name": "a"}});
    assert_eq!(server.create(maps, &map).status, 201);
    let deleted = server.request(Some("admin"), "DELETE", &format!("{maps}/a"));
    assert_eq!(deleted.status, 200);
    assert!(
        deleted.head.contains("somebody needs this"),
        "{}",
        deleted.head
    );
    assert!(deleted.head.contains("cache-control: no-cache, private"));
    assert_eq!(server.create(PODS, &pod("web")).status, 201);
    let eviction = json!({"kind": "Eviction", "metadata": {"name": "web"}});
    let evicted = server.create(&format!("{PODS}/web/eviction"), &eviction);
    assert_eq!(evicted.status, 201);
    assert_eq!(evicted.head.matches("somebody needs this").count(), 1);
}

#[test]
fn changes_are_in_the_audit_log() {
    let setup = Setup::new();
    log_changes(&setup);
    let server = setup.start();
    let labels = json!({"pod-security.kubernetes.io/audit": "restricted"});
    let namespace = json!({"metadata": {"name": "a", "labels": labels}});
    assert_eq!(server.create("/api/v1/namespaces", &namespace).status, 201);
    let pods = "/api/v1/namespaces/a/pods";
    let mut web = pod("");
    web["metadata"] = json!({"generateName": "web-"});
    let created = server.create(&format!("{pods}?fieldManager=test"), &web);
    assert_eq!(created.status, 201);
    let secrets = "/api/v1/namespaces/a/secrets";
    let secret = json!({"metadata": {"name": "s"}, "stringData": {"key": "very-hidden"}});
    assert_eq!(server.create(secrets, &secret).status, 201);
    assert_eq!(server.create(secrets, &secret).status, 409);
    assert_eq!(server.get(Some("admin"), pods).status, 200);
    assert_eq!(server.get(Some("node"), secrets).status, 403);
    assert_eq!(server.get(None, "/livez").status, 200);

    let path = setup.data_dir().join("audit/audit.log");
    let mode = fs::metadata(&path).expect("metadata").permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let log = fs::read_to_string(&path).expect("read");
    assert!(!log.contains("very-hidden"), "{log}");
    let events = log
        .lines()
        .map(|line| serde_json::from_str(line).expect("event"));
    let events: Vec<Value> = events.collect();
    let summary: Vec<_> = events
        .iter()
        .map(|event| {
            let get = |value: &Value| value.as_str().unwrap_or_default().to_owned();
            let object = &event["objectRef"];
            (
                get(&event["verb"]),
                get(&object["resource"]),
                event["responseStatus"]["code"].as_u64().expect("code"),
            )
        })
        .collect();
    let expected = [
        ("create", "namespaces", 201),
        ("create", "pods", 201),
        ("create", "secrets", 201),
        ("create", "secrets", 409),
        ("list", "secrets", 403),
    ];
    let expected = expected.map(|(verb, plural, code)| (verb.to_owned(), plural.to_owned(), code));
    assert_eq!(summary, expected);
    let created = &events[1];
    assert_eq!(created["user"]["username"], "kubelik-admin");
    assert_eq!(created["requestURI"], format!("{pods}?fieldManager=test"));
    assert_eq!(created["objectRef"]["namespace"], "a");
    assert_eq!(created["sourceIPs"], json!(["127.0.0.1"]));
    let name = created["objectRef"]["name"].as_str().expect("name");
    assert!(name.starts_with("web-") && name.len() > 4, "{name}");
    let notes = &created["annotations"];
    assert_eq!(notes["authorization.k8s.io/decision"], "allow");
    let policy = "pod-security.kubernetes.io/enforce-policy";
    assert_eq!(notes[policy], "privileged:latest");
    let violations = &notes["pod-security.kubernetes.io/audit-violations"];
    let violations = violations.as_str().expect("violations");
    assert!(violations.contains("restricted:latest"), "{violations}");
    let conflict = &events[3]["responseStatus"];
    assert_eq!(conflict["reason"], "AlreadyExists");
    // It could repeat a value.
    assert_eq!(conflict["message"], Value::Null);
    let refused = &events[4];
    assert_eq!(
        refused["annotations"]["authorization.k8s.io/decision"],
        "forbid"
    );
}

#[test]
fn certificates_can_be_replaced() {
    let setup = Setup::new();
    let server = setup.start();
    let copy = setup.dir.path().join("copy");
    fs::create_dir(&copy).expect("create directory");
    for name in ["admin.crt", "admin.key"] {
        fs::copy(server.pki.join(name), copy.join(name)).expect("copy");
    }
    let kubeconfig = setup.data_dir().join("admin.kubeconfig");
    let read = || fs::read_to_string(&kubeconfig).expect("read kubeconfig");
    let before = read();
    let (code, _, error) = kbk(&setup, &["cert", "rotate", "--all"]);
    assert_eq!(code, Some(1));
    assert!(error.contains("in use by another process"), "{error}");

    // The server continues with new ones, and still accepts the others.
    assert_eq!(kbk(&setup, &["cert", "rotate"]).0, Some(0));
    let start = Instant::now();
    while read() == before && start.elapsed() < LIMIT {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_ne!(read(), before);
    assert_eq!(server.get(Some("admin"), PODS).status, 200);
    let new = [&server.pki, &copy].map(|directory| certificate(&directory.join("admin.crt")));
    assert_ne!(new[0], new[1]);
    let connection = server.connect(Some((&copy, "admin")));
    drop(connection);

    server.signal("TERM");
    assert_eq!(server.wait().0, Some(0));
    let authority = fs::read(setup.data_dir().join("pki/ca.crt")).expect("read");
    let (code, output, error) = kbk(&setup, &["cert", "rotate", "--all"]);
    assert_eq!(code, Some(0), "{error}");
    assert!(output.contains("pki.replaced-1"), "{output}");
    let server = setup.start();
    let new_authority = fs::read(setup.data_dir().join("pki/ca.crt")).expect("read");
    assert_ne!(new_authority, authority);
    assert_eq!(server.get(Some("admin"), PODS).status, 200);
    let mut connection = server.connect(Some((&copy, "admin")));
    let result = connection
        .write_all(b"GET /api HTTP/1.0\r\n\r\n")
        .and_then(|()| connection.read_to_string(&mut String::new()));
    assert!(result.is_err(), "the earlier certificate is refused");
}

#[test]
fn problems_can_be_examined() {
    let setup = Setup::new();
    let (_, output, _) = kbk(&setup, &["doctor", "--json"]);
    let checks: Value = serde_json::from_str(&output).expect("JSON");
    let find = |checks: &Value, name: &str| {
        let mut checks = checks.as_array().expect("list").iter();
        checks.find(|check| check["name"] == name).cloned()
    };
    let server = find(&checks, "server").expect("check");
    assert_eq!(server["outcome"], "warning", "{server}");
    assert!(find(&checks, "ports").is_some());

    let server = setup.start();
    let secret = json!({"metadata": {"name": "hidden"}, "stringData": {"a": "hunter2"}});
    let path = "/api/v1/namespaces/default/secrets";
    assert_eq!(server.create(path, &secret).status, 201);
    let mut web = pod("web");
    web["spec"]["containers"][0]["env"] = json!([{"name": "PASSWORD", "value": "hunter2"}]);
    assert_eq!(server.create(PODS, &web).status, 201);
    let (_, output, _) = kbk(&setup, &["doctor", "--json"]);
    let checks: Value = serde_json::from_str(&output).expect("JSON");
    assert!(find(&checks, "ports").is_none());
    for name in ["certificates", "file permissions"] {
        let check = find(&checks, name).expect("check");
        assert_eq!(check["outcome"], "ok", "{check}");
    }
    let kubeconfig = setup.data_dir().join("admin.kubeconfig");
    let mode = fs::Permissions::from_mode(0o644);
    fs::set_permissions(kubeconfig, mode).expect("set permissions");
    let (code, output, _) = kbk(&setup, &["doctor"]);
    assert_eq!(code, Some(1));
    assert!(output.contains("chmod 600"), "{output}");

    let (code, output, error) = kbk(&setup, &["debug", "bundle.tar.gz"]);
    assert_eq!(code, Some(0), "{error}");
    assert!(output.contains("bundle.tar.gz"), "{output}");
    let listing = Command::new("tar")
        .args(["--extract", "--to-stdout", "--file"])
        .arg(setup.dir.path().join("bundle.tar.gz"))
        .output()
        .expect("run tar");
    let text = String::from_utf8_lossy(&listing.stdout);
    assert!(text.contains("\"name\": \"web\""), "no pods");
    for secret in ["hunter2", "PRIVATE KEY", "client-key-data"] {
        assert!(!text.contains(secret), "{secret} is in the bundle");
    }
}

/// Run a copy of the program that an upgrade can replace.
fn installed(setup: &Setup, program: &str, arguments: &[&str]) -> (Option<i32>, String, String) {
    let output = Command::new(setup.dir.path().join("bin").join(program))
        .env_clear()
        .env("HOME", setup.dir.path())
        .args(arguments)
        .arg("--data-dir")
        .arg(setup.data_dir())
        .output()
        .expect("run the copy");
    let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
    (
        output.status.code(),
        text(output.stdout),
        text(output.stderr),
    )
}

/// Create a release whose program is a script, and return the path of the archive.
fn release(setup: &Setup, version: &str) -> String {
    let (_, own, _) = installed(setup, "kbk", &["version", "--json"]);
    let mut description: Value = serde_json::from_str(&own).expect("JSON");
    description["version"] = json!(version);
    let name = format!("kbk-{version}");
    let directory = setup.dir.path().join(&name);
    fs::create_dir(&directory).expect("create");
    let script = format!("#!/bin/sh\n[ \"$1\" = config ] || echo '{description}'\n");
    fs::write(directory.join("kbk"), script).expect("write");
    let archive = setup.dir.path().join(format!("{name}.tar.gz"));
    let status = Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(setup.dir.path())
        .arg(&name)
        .status()
        .expect("run tar");
    assert!(status.success());
    archive.to_str().expect("path").to_owned()
}

#[test]
fn a_broken_version_is_replaced_by_the_previous_one() {
    let setup = Setup::new();
    let bin = setup.dir.path().join("bin");
    fs::create_dir(&bin).expect("create");
    fs::copy(env!("CARGO_BIN_EXE_kbk"), bin.join("kbk")).expect("copy");
    let own = fs::read(bin.join("kbk")).expect("read");
    let archive = release(&setup, "9.0.0");
    let upgrade = ["upgrade", "--allow-unsigned", &archive];
    let (code, _, error) = installed(&setup, "kbk", &upgrade);
    assert_eq!(code, Some(1));
    assert!(error.contains("does not contain the state"), "{error}");
    drop(setup.start());

    let (code, _, error) = installed(&setup, "kbk", &["upgrade", &archive]);
    assert_eq!(code, Some(1));
    assert!(error.contains("cannot verify"), "{error}");
    let (code, _, error) = installed(&setup, "kbk", &["rollback"]);
    assert_eq!(code, Some(1));
    assert!(error.contains("no previous version"), "{error}");
    let old = release(&setup, "0.0.1");
    let (code, _, error) = installed(&setup, "kbk", &["upgrade", "--allow-unsigned", &old]);
    assert_eq!(code, Some(1));
    assert!(error.contains("older"), "{error}");
    assert!(!bin.join("kbk.next").exists() && !bin.join("kbk.previous").exists());

    let (code, output, error) = installed(&setup, "kbk", &upgrade);
    assert_eq!(code, Some(0), "{error}");
    assert!(output.contains("9.0.0 is installed"), "{output}");
    assert!(fs::read(bin.join("kbk")).expect("read").starts_with(b"#!"));
    let (code, _, error) = installed(&setup, "kbk.previous", &upgrade);
    assert_eq!(code, Some(1));
    assert!(error.contains("this is the previous version"), "{error}");
    // The service runs this before each start.
    for _ in 0..3 {
        let (code, output, error) = installed(&setup, "kbk.previous", &["guard"]);
        assert_eq!((code, output.as_str()), (Some(0), ""), "{error}");
        assert!(bin.join("kbk.previous").exists());
    }
    let (code, output, error) = installed(&setup, "kbk.previous", &["guard"]);
    assert_eq!(code, Some(0), "{error}");
    assert!(output.contains("it ended 3 times"), "{output}");
    assert!(fs::read(bin.join("kbk")).expect("read") == own);
    assert!(!bin.join("kbk.previous").exists());

    // Users can also decide this.
    assert_eq!(installed(&setup, "kbk", &upgrade).0, Some(0));
    let (code, output, error) = installed(&setup, "kbk.previous", &["rollback"]);
    assert_eq!(code, Some(0), "{error}");
    assert!(output.contains("is back"), "{output}");
    assert!(fs::read(bin.join("kbk")).expect("read") == own);
    drop(setup.start());
}

#[test]
fn keys_stay_without_a_datastore() {
    let setup = Setup::new();
    let server = setup.start();
    server.signal("TERM");
    server.wait();
    for name in ["kubelik.db", "kubelik.db-wal", "kubelik.db-shm"] {
        let _ = fs::remove_file(setup.data_dir().join(name));
    }
    let names = || {
        let files = fs::read_dir(setup.data_dir()).expect("directory");
        let names = files.map(|file| file.expect("file").file_name());
        let mut names: Vec<_> = names.collect();
        names.sort();
        names
    };
    let before = names();
    let (code, _, error) = kbk(&setup, &["cert", "rotate", "--all"]);
    assert_eq!(code, Some(1));
    assert!(error.contains("kubelik.db"), "{error}");
    assert_eq!(names(), before);
}

#[test]
fn a_cluster_is_exported_and_created_again() {
    let setup = Setup::new();
    let server = setup.start();
    let definition = json!({
        "metadata": {"name": "widgets.example.org"},
        "spec": {
            "group": "example.org",
            "scope": "Namespaced",
            "names": {"plural": "widgets", "kind": "Widget"},
            "versions": [{"name": "v1", "served": true, "storage": true, "schema":
                {"openAPIV3Schema": {"type": "object", "x-kubernetes-preserve-unknown-fields": true}}}],
        },
    });
    let labels = json!({"app": "web"});
    let template = json!({"metadata": {"labels": labels},
        "spec": {"containers": [{"name": "web", "image": "nginx"}]}});
    let created = [
        ("/api/v1/namespaces", json!({"metadata": {"name": "shop"}})),
        (
            "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
            definition,
        ),
        (
            "/api/v1/namespaces/shop/configmaps",
            json!({"metadata": {"name": "settings"}, "data": {"script": "#!/bin/sh\necho hi\n"}}),
        ),
        (
            "/api/v1/namespaces/shop/secrets",
            json!({"metadata": {"name": "password"}, "stringData": {"p": "x"}}),
        ),
        (
            "/api/v1/namespaces/shop/services",
            json!({"metadata": {"name": "web"}, "spec": {"selector": labels,
                "ports": [{"port": 80}]}}),
        ),
        (
            "/apis/apps/v1/namespaces/shop/deployments",
            json!({"metadata": {"name": "web", "labels": labels}, "spec": {"replicas": 2,
                "selector": {"matchLabels": labels}, "template": template}}),
        ),
    ];
    for (path, body) in &created {
        let response = server.create(path, body);
        assert_eq!(response.status, 201, "{path}: {}", response.body);
    }
    let start = Instant::now();
    let widgets = "/apis/example.org/v1/namespaces/shop/widgets";
    let widget = json!({"apiVersion": "example.org/v1", "kind": "Widget",
        "metadata": {"name": "blue"}, "spec": {"color": "blue"}});
    while server.create(widgets, &widget).status != 201 {
        assert!(start.elapsed() < LIMIT, "the type of widgets is not ready");
        std::thread::sleep(Duration::from_millis(50));
    }
    // The ReplicaSet of the Deployment must not be part of the export.
    let sets = "/apis/apps/v1/namespaces/shop/replicasets";
    while server.get(Some("admin"), sets).json()["items"] == json!([]) {
        assert!(start.elapsed() < LIMIT, "no ReplicaSet");
        std::thread::sleep(Duration::from_millis(50));
    }

    let (code, yaml, errors) = kbk(&setup, &["export"]);
    assert_eq!(code, Some(0), "{errors}");
    assert!(errors.contains("left out 1 Secrets"), "{errors}");
    assert!(
        yaml.contains("# Secrets are left out: shop/password."),
        "{yaml}"
    );
    assert!(
        yaml.contains("  script: |\n    #!/bin/sh\n    echo hi\n"),
        "{yaml}"
    );
    let (code, json, errors) = kbk(&setup, &["export", "--json", "--secrets"]);
    assert_eq!(code, Some(0), "{errors}");
    let export: Value = serde_json::from_str(&json).expect("JSON");
    let objects = export["items"].as_array().expect("items");
    let names: Vec<String> = objects
        .iter()
        .map(|object| {
            format!(
                "{} {}",
                object["kind"].as_str().unwrap_or_default(),
                object["metadata"]["name"].as_str().unwrap_or_default()
            )
        })
        .collect();
    assert_eq!(
        names,
        [
            "Namespace shop",
            "CustomResourceDefinition widgets.example.org",
            "ConfigMap settings",
            "Secret password",
            "Service web",
            "Deployment web",
            "Widget blue",
        ]
    );
    for object in objects {
        let metadata = &object["metadata"];
        for added in [
            "uid",
            "resourceVersion",
            "creationTimestamp",
            "managedFields",
        ] {
            assert!(metadata[added].is_null(), "{added} in {object}");
        }
        assert!(object["status"].is_null(), "{object}");
    }

    // Another cluster takes them as they are.
    let other = Setup::new();
    let copy = other.start();
    let paths = [
        "/api/v1/namespaces",
        "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
        "/api/v1/namespaces/shop/configmaps",
        "/api/v1/namespaces/shop/secrets",
        "/api/v1/namespaces/shop/services",
        "/apis/apps/v1/namespaces/shop/deployments",
        widgets,
    ];
    for (path, object) in paths.iter().zip(objects) {
        let start = Instant::now();
        loop {
            let response = copy.create(path, object);
            if response.status == 201 {
                break;
            }
            // The type of widgets takes a moment.
            assert!(start.elapsed() < LIMIT, "{path}: {}", response.body);
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let get = |path: &str| copy.get(Some("admin"), path).json();
    assert_eq!(
        get("/apis/apps/v1/namespaces/shop/deployments/web")["spec"]["replicas"],
        2
    );
    assert_eq!(get(&format!("{widgets}/blue"))["spec"]["color"], "blue");
    assert_eq!(
        get("/api/v1/namespaces/shop/secrets/password")["data"]["p"],
        "eA=="
    );
}
