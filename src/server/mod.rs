//! The `kbk server` process.

mod aggregation;
mod audit;
mod connections;
mod discovery;
mod http;
mod json;
mod links;
mod metrics;
mod notify;
mod openapi;
mod protobuf;
mod proxy;
mod questions;
mod resources;
mod reviews;
mod status;
mod streams;
mod tls;
mod usage;
mod watch;
mod webhook;
mod websocket;

use std::fs::{self, DirBuilder};
use std::io::{self, IsTerminal};
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::{Extension, Router, middleware};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use thiserror::Error;
use time::OffsetDateTime;
use tokio::net::{TcpListener, TcpStream};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{mpsc, oneshot, watch as watch_channel};
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use tokio_rustls::{TlsAcceptor, rustls};
use tracing::{debug, error, info, warn};
use tracing_subscriber::Layer;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use self::aggregation::Aggregator;
use self::audit::{Audit, Peer};
use self::connections::{Connections, Guard};
use self::questions::Questions;
use crate::api::document::{format_time, name as name_of, text};
use crate::api::{ApiError, NODES, Registry, is_dns_subdomain};
use crate::auth::tokens::KeyError;
use crate::auth::{Authority, Issuer};
use crate::config::{EffectiveConfig, LogFormat, LogLevel, Mode, ResolvedConfig};
use crate::container;
use crate::datastore::{self, Recovery, Selector, Snapshots, Store, StoreError};
use crate::pki::{self, Front, Pki, PkiError};
use crate::telemetry::Telemetry;
use crate::upgrade::{self, Trial, Updates};
use crate::usage::Meter;
use crate::{agent, controllers, files, kubeconfig};
pub(crate) use status::PATH as STATUS_PATH;

/// How long a client may take for the TLS handshake or to send request headers.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(10);
/// How often HTTP/2 clients have to show that they are still there.
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// How long open requests may take to finish during shutdown.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the agent may take to stop containerd during shutdown.
const AGENT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long operations on files may take to finish during shutdown.
const BLOCKING_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the agent may take to stop all Pods when the machine shuts down.
const HALT_TIMEOUT: Duration = Duration::from_secs(75);
/// Watch history is kept for one to two of these intervals.
const COMPACTION_INTERVAL: Duration = Duration::from_secs(300);
/// How often the server checks whether it is time for a snapshot.
const SNAPSHOT_CHECK: Duration = Duration::from_secs(60);
/// How often the server checks its certificates.
const CERTIFICATE_CHECK: Duration = Duration::from_secs(10);

/// Errors that prevent the server from starting.
#[derive(Debug, Error)]
pub enum ServerError {
    #[error("rootful mode requires root; use --mode rootless to run as a regular user")]
    NotRoot,
    #[error("host name {0:?} cannot be used as a node name")]
    NodeName(String),
    #[error("cannot listen on {address}: {source}")]
    Listen {
        address: SocketAddr,
        #[source]
        source: io::Error,
    },
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot start the runtime: {0}")]
    Runtime(#[source] io::Error),
    #[error(transparent)]
    Pki(#[from] PkiError),
    #[error("{path}: {source}")]
    TokenKey {
        path: PathBuf,
        #[source]
        source: KeyError,
    },
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("cannot prepare the API: {}", .0.message)]
    Api(ApiError),
    #[error("{0} does not contain the state of kubelik")]
    NoData(PathBuf),
    #[error("this build has no container runtime, or XDG_RUNTIME_DIR is not set")]
    NoRuntime,
    #[error("the check is not complete: {0}")]
    Check(#[source] io::Error),
    #[error("cannot reset: {0}")]
    Reset(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("cannot set up TLS: {0}")]
    Tls(#[from] rustls::Error),
    #[error("the certificate authority changed while the server runs; restart the server")]
    AuthorityChanged,
    #[error("the datastore is damaged; the next start returns to the latest snapshot")]
    Damaged,
    #[error("the new version does not work: {0}; kbk rollback returns to the previous one")]
    Unhealthy(String),
}

/// Nobody else can look into the data directory, because it has files of Pods with Secrets.
fn protect(data_dir: &Path) -> io::Result<()> {
    let metadata = fs::metadata(data_dir)?;
    if metadata.mode() & 0o077 == 0 {
        return Ok(());
    }
    // Somebody created it, for example as a volume or a mount point. It can also be a directory with other
    // files that others need.
    let is_own = data_dir.join("kubelik.db").exists()
        || fs::read_dir(data_dir)?.all(|entry| {
            entry.is_ok_and(|entry| {
                ["images", "lost+found", "storage"]
                    .iter()
                    .any(|name| entry.file_name() == *name)
            })
        });
    if !is_own {
        return Err(io::Error::other(format!(
            "other users can access it, and it has other files; use another directory, or run: chmod 700 {}",
            data_dir.display()
        )));
    }
    fs::set_permissions(data_dir, fs::Permissions::from_mode(0o700))?;
    warn!("other users cannot access {} any more", data_dir.display());
    Ok(())
}

/// Run the server until it receives SIGTERM or SIGINT.
pub fn run(resolved: &ResolvedConfig) -> Result<(), ServerError> {
    let config = &resolved.effective;
    let telemetry = Arc::new(Telemetry::default());
    init_logging(config.log_level, config.log_format);
    check_user(config.mode)?;

    let data_dir = &config.data_dir;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(data_dir)
        .map_err(io_error(data_dir))?;
    protect(data_dir).map_err(io_error(data_dir))?;
    // Opening the store takes a lock, so nothing below runs twice for the same directory.
    let snapshots = Snapshots::new(data_dir.join("snapshots"));
    upgrade::save_state(data_dir);
    let (store, recovery) = datastore::open(&data_dir.join("kubelik.db"), &snapshots)?;
    if let Some(recovery) = &recovery {
        report_recovery(recovery);
    }
    let trial = Trial::begin(data_dir);
    let node_name = node_name(&store)?;
    let renewal = Renewal {
        directory: data_dir.join("pki"),
        node_name: node_name.clone(),
        address: SocketAddr::new(config.api.bind_address, config.api.port),
        kubeconfig: data_dir.join("admin.kubeconfig"),
    };
    let pki = renewal.ensure()?;
    if !pki.issued.is_empty() {
        info!("issued certificates: {}", pki.issued.join(", "));
    }
    let (path, key) = pki::token_key(&data_dir.join("pki"))?;
    let tokens = Issuer::from_pem(&key).map_err(|source| ServerError::TokenKey { path, source })?;
    let audit = data_dir.join(crate::audit::DIRECTORY);
    let audit = Audit::open(config.audit_log, data_dir).map_err(io_error(&audit))?;
    let authority = Authority {
        ca_certificate: pki.ca_certificate.as_str().into(),
        tokens: Arc::new(tokens),
    };
    let registry = Arc::new(Registry::new(store.clone()).map_err(ServerError::Api)?);
    let (identity, current) = watch_channel::channel(Certificates::new(&pki)?);
    let (front_sender, front_ca) = watch_channel::channel(pki.front.ca_certificate.as_str().into());
    let address = renewal.address;
    let runtime = tokio::runtime::Runtime::new().map_err(ServerError::Runtime)?;
    let result = runtime.block_on(async {
        let mut signals = Signals::new().map_err(ServerError::Runtime)?;
        let damage = store.damage();
        let listener = TcpListener::bind(address)
            .await
            .map_err(|source| ServerError::Listen { address, source })?;

        let url = kubeconfig::server_url(address.ip(), address.port());
        renewal.write_kubeconfig(&pki)?;
        info!(
            "serving the API at {url}; administrator kubeconfig: {}",
            renewal.kubeconfig.display()
        );
        notify::send("READY=1");

        let cleaning = tokio::spawn(clean_regularly(registry.clone()));
        let saving = tokio::spawn(save_regularly(
            store,
            snapshots.clone(),
            Duration::from_mins(config.datastore.snapshot_interval_minutes.into()),
            config.datastore.snapshot_retention as usize,
            telemetry.clone(),
        ));
        let renewing = tokio::spawn(renew_regularly(
            renewal,
            pki,
            (identity, front_sender),
            telemetry.clone(),
        ));
        let stopping = watch_channel::Sender::new(false);
        let meter = Arc::new(Meter::default());
        let settings = agent_settings(config, node_name, meter.clone(), telemetry.clone());
        // They run in Pods.
        let addons = settings.is_some().then_some(config.addons);
        let manager = |name| Arc::new(registry.for_manager(name));
        let access = settings.as_ref().map(agent::Access::new);
        let aggregator =
            Aggregator::new(manager("kube-apiserver"), access.clone(), current.clone());
        let aggregator = Arc::new(aggregator);
        let questions = Arc::new(Questions::new(aggregator.clone()));
        let autoscaling = controllers::Autoscaling::new(meter.clone()).with_source(questions);
        let controllers = tokio::spawn(controllers::run(
            manager("kube-controller-manager"),
            controllers::Settings {
                authority: authority.clone(),
                front_ca,
                api_port: config.api.port,
                addons,
                autoscaling,
                telemetry: telemetry.clone(),
                signer: Some(pki::Signer::new(&data_dir.join("pki"))),
            },
        ));
        registry.set_caller(Arc::new(webhook::HttpCaller {
            access: access.clone(),
            runtime: tokio::runtime::Handle::current(),
        }));
        let aggregating = tokio::spawn(aggregator.clone().run());
        let (halt, halting) = oneshot::channel();
        let (sockets, incoming) = mpsc::channel(1);
        let listeners = Listeners {
            main: listener,
            inside: None,
            incoming,
        };
        let agent = settings
            .map(|settings| {
                let tokens = authority.tokens.clone();
                agent::run(
                    manager("kubelet"),
                    tokens,
                    settings,
                    sockets,
                    halting,
                    stopping.subscribe(),
                )
            })
            .map(tokio::spawn);
        let updates = Arc::new(Updates::default());
        let checking = upgrade::check_regularly(resolved.clone(), updates.clone());
        let checking = tokio::spawn(checking);
        let state = http::AppState {
            registry,
            authority,
            authorizer: Arc::default(),
            stopping: stopping.subscribe(),
            access,
            meter,
            telemetry,
            addons,
            snapshots,
            certificates: current.clone(),
            recovered: recovery.map(|recovery| recovery.snapshot.time),
            data_dir: data_dir.clone(),
            has_update_source: config.updates.source.is_some(),
            updates,
            audit,
            aggregator,
        };
        let failure = watch_for_failures(damage, trial, state.clone());
        let router = http::router(state);
        let result = serve(
            listeners,
            current,
            router,
            &mut signals,
            failure,
            &stopping,
            halt,
        )
        .await;
        checking.abort();
        aggregating.abort();
        cleaning.abort();
        saving.abort();
        renewing.abort();
        controllers.abort();
        if let Some(agent) = agent
            && timeout(AGENT_TIMEOUT, agent).await.is_err()
        {
            warn!("the agent does not stop");
        }
        info!("stopped");
        result
    });
    // Work on the files of a volume can take much longer. The next start repeats it.
    runtime.shutdown_timeout(BLOCKING_TIMEOUT);
    result
}

/// Delete all containers and the state of the server. Returns files in the data directory that
/// do not belong to kubelik and are therefore still there, and the directory of the volumes if they
/// should stay.
pub fn reset(config: &EffectiveConfig, delete_volumes: bool) -> Result<Vec<PathBuf>, ServerError> {
    init_logging(config.log_level, config.log_format);
    check_user(config.mode)?;
    let data_dir = &config.data_dir;
    if !data_dir.exists() {
        return Ok(Vec::new());
    }
    let database = data_dir.join("kubelik.db");
    // Never touch a directory that only happens to have the same names inside.
    if !database.exists() && !data_dir.join("kubelik.db.lock").exists() {
        let volumes = data_dir.join(agent::VOLUMES);
        // An earlier reset kept them.
        if volumes.exists() {
            return Ok(vec![volumes]);
        }
        return Err(ServerError::NoData(data_dir.clone()));
    }
    // The server must not run in the meantime.
    let lock = datastore::lock(&database)?;
    if let Some(settings) = agent_settings(config, String::new(), Arc::default(), Arc::default()) {
        tokio::runtime::Runtime::new()
            .map_err(ServerError::Runtime)?
            .block_on(agent::reset(&settings, delete_volumes))
            .map_err(ServerError::Reset)?;
    } else if data_dir.join("agent").exists() {
        return Err(ServerError::Reset("containers cannot be removed".into()));
    }
    let entries = fs::read_dir(data_dir).map_err(io_error(data_dir))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();
        if [
            crate::audit::DIRECTORY,
            "pki",
            "pki.restore",
            "restore.partial",
            "snapshots",
            "upgrade",
        ]
        .contains(&&*name)
            || name.starts_with("pki.replaced-")
        {
            files::remove_tree(&path).map_err(io_error(&path))?;
        } else if name == "upgrade.json.partial"
            || name.starts_with("kubelik.db.") && name != "kubelik.db.lock"
        {
            fs::remove_file(&path).map_err(io_error(&path))?;
        }
    }
    // The lock comes last, so that an interrupted reset can be repeated.
    for name in [
        "upgrade.json",
        "upgrade.lock",
        "admin.kubeconfig",
        "kubelik.db-shm",
        "kubelik.db-wal",
        "kubelik.db",
        "kubelik.db.lock",
    ] {
        let path = data_dir.join(name);
        match fs::remove_file(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(io_error(&path)(error));
            }
            _ => {}
        }
    }
    drop(lock);
    let entries = fs::read_dir(data_dir).map_err(io_error(data_dir))?;
    let mut others: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    others.sort();
    if others.is_empty() {
        fs::remove_dir(data_dir).map_err(io_error(data_dir))?;
    }
    Ok(others)
}

/// Look for what a reset should have removed.
pub fn residue(config: &EffectiveConfig) -> Result<Vec<String>, ServerError> {
    check_user(config.mode)?;
    let settings = agent_settings(config, String::new(), Arc::default(), Arc::default());
    let settings = settings.ok_or_else(|| ServerError::NoRuntime)?;
    let mut found = agent::residue(&settings).map_err(ServerError::Check)?;
    let entries = fs::read_dir(&config.data_dir).into_iter().flatten();
    found.extend(entries.flatten().filter_map(|entry| {
        let name = entry.file_name();
        let name = name.to_str()?;
        let is_own = name.starts_with("kubelik.db")
            || name.starts_with("pki.replaced-")
            || name.starts_with("upgrade")
            || [
                "admin.kubeconfig",
                crate::audit::DIRECTORY,
                "pki",
                "pki.restore",
                "restore.partial",
                "snapshots",
            ]
            .contains(&name);
        is_own.then(|| format!("the file {}", entry.path().display()))
    }));
    Ok(found)
}

/// Decide whether this server can run Pods.
fn agent_settings(
    config: &EffectiveConfig,
    node_name: String,
    meter: Arc<Meter>,
    telemetry: Arc<Telemetry>,
) -> Option<agent::Settings> {
    let Some(payload) = agent::payload::embedded() else {
        warn!("pods do not run: this build does not contain a container runtime");
        return None;
    };
    let rootless = config.mode == Mode::Rootless;
    let Some(state_dir) = agent::state_dir(rootless) else {
        warn!("pods do not run: XDG_RUNTIME_DIR is not set, which needs a login session");
        return None;
    };
    Some(agent::Settings {
        node_name,
        address: config.api.bind_address,
        api_port: config.api.port,
        load_balancer: config.addons.load_balancer,
        data_dir: config.data_dir.clone(),
        state_dir,
        payload,
        rootless,
        meter,
        telemetry,
    })
}

/// Where the server accepts connections.
struct Listeners {
    main: TcpListener,
    /// For Pods, which cannot always reach the other one.
    inside: Option<TcpListener>,
    /// Replaces the listener for Pods.
    incoming: mpsc::Receiver<TcpListener>,
}

impl Listeners {
    async fn accept(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
        loop {
            let inside = async {
                match &self.inside {
                    Some(listener) => listener.accept().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                accepted = self.main.accept() => return accepted,
                accepted = inside => return accepted,
                Some(listener) = self.incoming.recv() => self.inside = Some(listener),
            }
        }
    }
}

/// What the server shows to clients.
#[derive(Clone)]
struct Certificates {
    tls: TlsAcceptor,
    /// For servers that extend the API.
    front: Arc<Front>,
    authority_expires: OffsetDateTime,
    expires: OffsetDateTime,
}

impl Certificates {
    fn new(pki: &Pki) -> Result<Self, rustls::Error> {
        Ok(Self {
            tls: TlsAcceptor::from(Arc::new(tls::server_config(pki)?)),
            front: Arc::new(pki.front.clone()),
            authority_expires: pki.authority_expires,
            expires: pki.expires,
        })
    }
}

/// What is needed to issue certificates again.
struct Renewal {
    directory: PathBuf,
    node_name: String,
    address: SocketAddr,
    kubeconfig: PathBuf,
}

impl Renewal {
    fn ensure(&self) -> Result<Pki, PkiError> {
        let now = OffsetDateTime::now_utc();
        pki::ensure(&self.directory, &self.node_name, self.address.ip(), now)
    }

    fn write_kubeconfig(&self, pki: &Pki) -> Result<(), ServerError> {
        let url = kubeconfig::server_url(self.address.ip(), self.address.port());
        kubeconfig::write(&self.kubeconfig, &kubeconfig::render(&url, pki))
            .map_err(io_error(&self.kubeconfig))?;
        Ok(())
    }

    /// Issue certificates again if it is time. Returns the new ones.
    fn renew(&self, current: &Pki) -> Result<Option<Pki>, ServerError> {
        // Otherwise a new authority would appear if somebody deletes the files.
        pki::check(&self.directory, OffsetDateTime::now_utc())?;
        let pki = self.ensure()?;
        if pki.ca_certificate != current.ca_certificate {
            return Err(ServerError::AuthorityChanged);
        }
        let is_same = pki.server == current.server
            && pki.admin == current.admin
            && pki.front == current.front;
        if is_same {
            return Ok(None);
        }
        self.write_kubeconfig(&pki)?;
        Ok(Some(pki))
    }
}

/// Replace certificates before they expire. Open connections continue.
async fn renew_regularly(
    renewal: Renewal,
    mut current: Pki,
    (identity, front_ca): (
        watch_channel::Sender<Certificates>,
        watch_channel::Sender<Arc<str>>,
    ),
    telemetry: Arc<Telemetry>,
) {
    let renewal = Arc::new(renewal);
    loop {
        sleep(CERTIFICATE_CHECK).await;
        let (worker, known) = (renewal.clone(), current.clone());
        let work = move || {
            let Some(pki) = worker.renew(&known)? else {
                return Ok(None);
            };
            let certificates = Certificates::new(&pki)?;
            Ok::<_, ServerError>(Some((pki, certificates)))
        };
        let result = match tokio::task::spawn_blocking(work).await {
            Ok(result) => result.map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        let state = match result {
            Ok(Some((pki, certificates))) => {
                info!("renewed certificates: {}", pki.issued.join(", "));
                front_ca.send_replace(pki.front.ca_certificate.as_str().into());
                current = pki;
                identity.send_replace(certificates);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(message) => Err(message),
        };
        if let Err(message) = &state
            && telemetry.state(status::CERTIFICATES) != Some(state.clone())
        {
            error!("cannot renew certificates: {message}");
        }
        telemetry.report(status::CERTIFICATES, state);
    }
}

/// Make the server issue new certificates. With `all`, this also replaces the certificate authority
/// and the key for tokens, so that no earlier credentials work any more. Returns where the previous
/// files are.
pub fn rotate_certificates(
    config: &EffectiveConfig,
    all: bool,
) -> Result<Option<PathBuf>, ServerError> {
    let data_dir = &config.data_dir;
    let directory = data_dir.join("pki");
    if !directory.join("ca.crt").exists() {
        return Err(ServerError::NoData(data_dir.clone()));
    }
    if !all {
        pki::remove_issued(&directory)?;
        return Ok(None);
    }
    let database = data_dir.join("kubelik.db");
    let _lock = datastore::lock(&database)?;
    Ok(Some(datastore::rotate_keys(&database)?))
}

/// Wait for a reason to stop the server: damage in the datastore, or a new version that does not
/// work.
async fn watch_for_failures(
    mut damage: watch_channel::Receiver<bool>,
    trial: Option<Trial>,
    state: http::AppState,
) -> ServerError {
    let trial = async {
        match trial {
            Some(trial) => {
                trial
                    .watch(async || status::current(&state).await.ok())
                    .await
            }
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        Ok(_) = damage.wait_for(|damage| *damage) => ServerError::Damaged,
        problem = trial => ServerError::Unhealthy(problem),
    }
}

/// Accept connections until a signal or a failure arrives, then let open requests finish.
async fn serve(
    mut listeners: Listeners,
    identity: watch_channel::Receiver<Certificates>,
    router: Router,
    signals: &mut Signals,
    failure: impl Future<Output = ServerError>,
    stopping: &watch_channel::Sender<bool>,
    halt: oneshot::Sender<agent::HaltRequest>,
) -> Result<(), ServerError> {
    let connections = Connections::new();
    let mut result = Ok(());
    let end = async {
        tokio::select! {
            () = signals.next() => {}
            failure = failure => {
                error!("{failure}");
                result = Err(failure);
            }
        }
    };
    accept(&mut listeners, &identity, &router, &connections, end).await;
    if result.is_ok() && is_system_stopping().await {
        info!("the system shuts down; stopping all pods");
        let (done, answer) = oneshot::channel();
        // Fails if there is no agent. Then nobody answers either.
        let _ = halt.send(done);
        // The hooks of Pods can still use the API.
        let end = async {
            tokio::select! {
                result = timeout(HALT_TIMEOUT, answer) => if result.is_err() {
                    warn!("not all pods have stopped");
                },
                () = signals.next() => warn!("not waiting for pods"),
            }
        };
        accept(&mut listeners, &identity, &router, &connections, end).await;
    }
    drop(listeners);
    info!("stopping");
    notify::send("STOPPING=1");
    // Watches do not end by themselves.
    stopping.send_replace(true);
    tokio::select! {
        () = connections.end() => {}
        () = sleep(SHUTDOWN_TIMEOUT) => warn!("closing connections with unfinished requests"),
        () = signals.next() => warn!("stopping immediately"),
    }
    result
}

/// Whether systemd stops this service because the machine shuts down or the user session ends. In
/// all other cases, containers continue.
async fn is_system_stopping() -> bool {
    if container::is_inside() {
        return true;
    }
    if std::env::var_os("NOTIFY_SOCKET").is_none() {
        return false;
    }
    let is_user = fs::metadata("/proc/self").is_ok_and(|process| process.uid() != 0);
    let output = tokio::process::Command::new("systemctl")
        .args(is_user.then_some("--user"))
        .arg("is-system-running")
        // Otherwise it reports its own state for this service.
        .env_remove("NOTIFY_SOCKET")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    match timeout(CLIENT_TIMEOUT, output).await {
        Ok(Ok(output)) => output.stdout.trim_ascii() == b"stopping",
        _ => false,
    }
}

/// Accept connections until `end` completes.
async fn accept(
    listeners: &mut Listeners,
    identity: &watch_channel::Receiver<Certificates>,
    router: &Router,
    connections: &Arc<Connections>,
    end: impl Future<Output = ()>,
) {
    tokio::pin!(end);
    loop {
        tokio::select! {
            () = &mut end => return,
            accepted = listeners.accept() => match accepted {
                Ok((stream, peer)) => {
                    let Some(guard) = connections.add() else {
                        warn!(%peer, "too many connections");
                        continue;
                    };
                    let tls = identity.borrow().tls.clone();
                    let connection =
                        serve_connection(stream, peer, tls, router.clone(), guard);
                    tokio::spawn(connection);
                }
                Err(error) => {
                    // For example too many open files. Waiting avoids a busy loop.
                    warn!("cannot accept connections: {error}");
                    sleep(Duration::from_millis(100)).await;
                }
            },
        }
    }
}

async fn serve_connection(
    stream: TcpStream,
    peer: SocketAddr,
    tls: TlsAcceptor,
    router: Router,
    mut guard: Guard,
) {
    // Watch events are small and should not wait for more data.
    let _ = stream.set_nodelay(true);
    let handshake = tokio::select! {
        result = timeout(CLIENT_TIMEOUT, tls.accept(stream)) => result,
        () = guard.has_to_end() => return,
    };
    let stream = match handshake {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => return debug!(%peer, "TLS handshake failed: {error}"),
        Err(_) => return debug!(%peer, "TLS handshake timed out"),
    };
    let session = stream.get_ref().1;
    if session.peer_certificates().is_some() {
        guard.activity.set_known();
    }
    let identity = Arc::new(tls::identity(session));
    let count = middleware::from_fn_with_state(guard.activity.clone(), connections::count);
    let router = router.layer(Extension(Peer(peer)));
    let service = TowerToHyperService::new(router.layer(Extension(identity)).layer(count));

    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(connections::IDLE_TIMEOUT);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(PING_INTERVAL)
        .keep_alive_timeout(CLIENT_TIMEOUT);
    let connection = builder
        .serve_connection_with_upgrades(TokioIo::new(stream), service)
        .into_owned();
    let mut connection = pin!(connection);
    let result = tokio::select! {
        result = connection.as_mut() => result,
        () = guard.has_to_end() => {
            // The client learns that it has to connect again, and open requests end.
            connection.as_mut().graceful_shutdown();
            tokio::select! {
                result = connection => result,
                // It does not have to answer.
                () = guard.activity.is_abandoned(CLIENT_TIMEOUT) => return,
            }
        }
    };
    if let Err(error) = result {
        debug!(%peer, "connection failed: {error}");
    }
}

/// Remove old events and old watch history.
async fn clean_regularly(registry: Arc<Registry>) {
    let mut ticks = interval(COMPACTION_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut previous = None;
    loop {
        ticks.tick().await;
        let registry = registry.clone();
        let result = tokio::task::spawn_blocking(move || {
            let current = registry.store().revision();
            if let Err(error) = registry.expire_events(OffsetDateTime::now_utc()) {
                error!("cannot remove old events: {}", error.message);
            }
            if let Some(revision) = previous {
                match registry.store().compact(revision) {
                    Ok(()) => debug!(revision, "compacted the watch history"),
                    Err(error) => error!("cannot compact the watch history: {error}"),
                }
            }
            current
        });
        match result.await {
            Ok(current) => previous = Some(current),
            Err(error) => error!("cleaning failed: {error}"),
        }
    }
}

/// Make snapshots, and report whether that works.
async fn save_regularly(
    store: Store,
    snapshots: Snapshots,
    pause: Duration,
    keep: usize,
    telemetry: Arc<Telemetry>,
) {
    loop {
        sleep(SNAPSHOT_CHECK).await;
        let (store, snapshots) = (store.clone(), snapshots.clone());
        let work = move || {
            let now = OffsetDateTime::now_utc();
            let last = snapshots.list()?.into_iter().next();
            // The clock could have been wrong when the last one was made.
            let is_recent = last.is_some_and(|last| (last.time..last.time + pause).contains(&now));
            if !is_recent {
                snapshots.create(&store, now, keep)?;
                debug!("made a snapshot of the datastore");
            }
            Ok::<_, StoreError>(())
        };
        let result = match tokio::task::spawn_blocking(work).await {
            Ok(result) => result.map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        if let Err(message) = &result {
            let message = format!("cannot make a snapshot of the datastore: {message}");
            // The same problem every minute says nothing new.
            if telemetry.state(status::SNAPSHOTS) != Some(result.clone()) {
                error!("{message}");
            }
        }
        telemetry.report(status::SNAPSHOTS, result);
    }
}

fn report_recovery(recovery: &Recovery) {
    for (path, reason) in &recovery.unusable {
        warn!("cannot use the snapshot {}: {reason}", path.display());
    }
    warn!(
        "{}; the server continues with the snapshot of {}, and later changes are lost",
        recovery.damage,
        format_time(recovery.snapshot.time)
    );
    if let Some(previous) = &recovery.previous {
        warn!("the damaged files are now {}", previous.display());
    }
}

struct Signals {
    terminate: Signal,
    interrupt: Signal,
}

impl Signals {
    fn new() -> io::Result<Self> {
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    async fn next(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.interrupt.recv() => {}
        }
    }
}

/// Log to stderr. Libraries only report warnings, because their details drown everything else.
fn init_logging(level: LogLevel, format: LogFormat) {
    let level = match level {
        LogLevel::Error => LevelFilter::ERROR,
        LogLevel::Warn => LevelFilter::WARN,
        LogLevel::Info => LevelFilter::INFO,
        LogLevel::Debug => LevelFilter::DEBUG,
        LogLevel::Trace => LevelFilter::TRACE,
    };
    let output = tracing_subscriber::fmt::layer()
        .with_writer(io::stderr)
        .with_ansi(io::stderr().is_terminal());
    let output = match format {
        LogFormat::Text => output.boxed(),
        LogFormat::Json => output.json().flatten_event(true).boxed(),
    };
    // Fails only if logging is already set up, which is fine.
    let _ = tracing_subscriber::registry()
        .with(output)
        .with(
            Targets::new()
                .with_default(level.min(LevelFilter::WARN))
                .with_target("kubelik", level),
        )
        .try_init();
}

fn check_user(mode: Mode) -> Result<(), ServerError> {
    // The owner of a process directory is the effective user of the process.
    let process = Path::new("/proc/self");
    let user = fs::metadata(process).map_err(io_error(process))?.uid();
    if mode == Mode::Rootful && user != 0 {
        return Err(ServerError::NotRoot);
    }
    Ok(())
}

/// The name of the node in the datastore. A new node gets the host name in lower case, which must be
/// a valid Kubernetes object name.
///
/// Pods and volumes belong to the name. It therefore stays when the host gets another name, or when
/// a backup continues on another machine.
fn node_name(store: &Store) -> Result<String, ServerError> {
    let path = Path::new("/proc/sys/kernel/hostname");
    let name = fs::read_to_string(path)
        .map_err(io_error(path))?
        .trim()
        .to_ascii_lowercase();
    let nodes = store.list(&Selector::new("", NODES.plural, None))?.items;
    let mut own = nodes.iter().map(|node| &node.value).filter(|node| {
        // Tests can create other nodes.
        text(node, &["status", "nodeInfo", "kubeletVersion"]).contains("+kubelik-")
    });
    if !own.clone().any(|node| name_of(node) == name)
        && let Some(node) = own.next()
    {
        return Ok(name_of(node).to_owned());
    }
    if is_dns_subdomain(&name) {
        Ok(name)
    } else {
        Err(ServerError::NodeName(name))
    }
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> ServerError {
    let path = path.to_path_buf();
    move |source| ServerError::Io { path, source }
}
