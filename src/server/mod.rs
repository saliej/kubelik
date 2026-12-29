//! The `knx server` process.

mod api;
mod notify;
mod tls;

use std::fs::{self, DirBuilder};
use std::io::{self, IsTerminal};
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::{Extension, Router};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::server::graceful::{GracefulShutdown, Watcher};
use hyper_util::service::TowerToHyperService;
use thiserror::Error;
use time::OffsetDateTime;
use tokio::net::{TcpListener, TcpStream};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use tokio_rustls::{TlsAcceptor, rustls};
use tracing::{debug, error, info, warn};
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::config::{EffectiveConfig, LogLevel, Mode};
use crate::datastore::{Store, StoreError};
use crate::kubeconfig;
use crate::pki::{self, PkiError};

/// How long a client may take for the TLS handshake or to send request headers.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long open requests may take to finish during shutdown.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
/// Watch history is kept for one to two of these intervals.
const COMPACTION_INTERVAL: Duration = Duration::from_secs(300);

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
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("cannot set up TLS: {0}")]
    Tls(#[from] rustls::Error),
}

/// Run the server until it receives SIGTERM or SIGINT.
pub fn run(config: &EffectiveConfig) -> Result<(), ServerError> {
    init_logging(config.log_level);
    check_user(config.mode)?;
    let node_name = node_name()?;

    let data_dir = &config.data_dir;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(data_dir)
        .map_err(io_error(data_dir))?;
    // Opening the store takes a lock, so nothing below runs twice for the same directory.
    let store = Store::open(&data_dir.join("konex.db"))?;
    let pki = pki::ensure(
        &data_dir.join("pki"),
        &node_name,
        config.api.bind_address,
        OffsetDateTime::now_utc(),
    )?;
    if !pki.issued.is_empty() {
        info!("issued certificates: {}", pki.issued.join(", "));
    }
    let tls = TlsAcceptor::from(Arc::new(tls::server_config(&pki)?));

    let address = SocketAddr::new(config.api.bind_address, config.api.port);
    tokio::runtime::Runtime::new()
        .map_err(ServerError::Runtime)?
        .block_on(async {
            let mut signals = Signals::new().map_err(ServerError::Runtime)?;
            let listener = TcpListener::bind(address)
                .await
                .map_err(|source| ServerError::Listen { address, source })?;

            let url = kubeconfig::server_url(address.ip(), address.port());
            let kubeconfig_path = data_dir.join("admin.kubeconfig");
            kubeconfig::write(&kubeconfig_path, &kubeconfig::render(&url, &pki))
                .map_err(io_error(&kubeconfig_path))?;
            info!(
                "serving the API at {url}; administrator kubeconfig: {}",
                kubeconfig_path.display()
            );
            notify::send("READY=1");

            let compaction = tokio::spawn(compact_regularly(store.clone()));
            serve(listener, tls, api::router(store), &mut signals).await;
            compaction.abort();
            info!("stopped");
            Ok(())
        })
}

/// Accept connections until a signal arrives, then let open requests finish.
async fn serve(listener: TcpListener, tls: TlsAcceptor, router: Router, signals: &mut Signals) {
    let connections = GracefulShutdown::new();
    loop {
        tokio::select! {
            () = signals.next() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    let connection =
                        serve_connection(stream, peer, tls.clone(), router.clone(), connections.watcher());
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
    drop(listener);
    info!("stopping");
    notify::send("STOPPING=1");
    tokio::select! {
        () = connections.shutdown() => {}
        () = sleep(SHUTDOWN_TIMEOUT) => warn!("closing connections with unfinished requests"),
        () = signals.next() => warn!("stopping immediately"),
    }
}

async fn serve_connection(
    stream: TcpStream,
    peer: SocketAddr,
    tls: TlsAcceptor,
    router: Router,
    watcher: Watcher,
) {
    // Watch events are small and should not wait for more data.
    let _ = stream.set_nodelay(true);
    let stream = match timeout(CLIENT_TIMEOUT, tls.accept(stream)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => return debug!(%peer, "TLS handshake failed: {error}"),
        Err(_) => return debug!(%peer, "TLS handshake timed out"),
    };
    let identity = Arc::new(tls::identity(stream.get_ref().1));
    let service = TowerToHyperService::new(router.layer(Extension(identity)));

    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(CLIENT_TIMEOUT);
    builder.http2().timer(TokioTimer::new());
    let connection = builder
        .serve_connection(TokioIo::new(stream), service)
        .into_owned();
    if let Err(error) = watcher.watch(connection).await {
        debug!(%peer, "connection failed: {error}");
    }
}

/// Remove old watch history.
async fn compact_regularly(store: Store) {
    let mut ticks = interval(COMPACTION_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut previous = None;
    loop {
        ticks.tick().await;
        let current = store.revision();
        if let Some(revision) = previous.replace(current) {
            let store = store.clone();
            match tokio::task::spawn_blocking(move || store.compact(revision)).await {
                Ok(Ok(())) => debug!(revision, "compacted the watch history"),
                Ok(Err(error)) => error!("cannot compact the watch history: {error}"),
                Err(error) => error!("compaction failed: {error}"),
            }
        }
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
fn init_logging(level: LogLevel) {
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
    // Fails only if logging is already set up, which is fine.
    let _ = tracing_subscriber::registry()
        .with(output)
        .with(
            Targets::new()
                .with_default(level.min(LevelFilter::WARN))
                .with_target("konex", level),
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

/// The host name in lower case, which must be a valid Kubernetes object name.
fn node_name() -> Result<String, ServerError> {
    let path = Path::new("/proc/sys/kernel/hostname");
    let name = fs::read_to_string(path)
        .map_err(io_error(path))?
        .trim()
        .to_ascii_lowercase();
    if is_dns_subdomain(&name) {
        Ok(name)
    } else {
        Err(ServerError::NodeName(name))
    }
}

/// Whether `name` is a DNS subdomain as defined by RFC 1123.
fn is_dns_subdomain(name: &str) -> bool {
    let is_alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    name.len() <= 253
        && name.split('.').all(|label| {
            let bytes = label.as_bytes();
            bytes.first().is_some_and(|byte| is_alphanumeric(*byte))
                && bytes.last().is_some_and(|byte| is_alphanumeric(*byte))
                && bytes
                    .iter()
                    .all(|byte| is_alphanumeric(*byte) || *byte == b'-')
        })
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> ServerError {
    let path = path.to_path_buf();
    move |source| ServerError::Io { path, source }
}

#[cfg(test)]
mod tests {
    use super::is_dns_subdomain;

    #[test]
    fn node_names_follow_kubernetes_rules() {
        for name in ["node", "node-1", "1.example.com"] {
            assert!(is_dns_subdomain(name), "{name}");
        }
        let long = "a".repeat(254);
        for name in ["", "my_pc", "-a", "a-", "a..b", "A", "a b", "(none)", &long] {
            assert!(!is_dns_subdomain(name), "{name}");
        }
    }
}
