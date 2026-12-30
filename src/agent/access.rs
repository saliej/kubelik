//! Direct access to containers for clients of the API: logs, commands, and ports.

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::time::sleep;
use tokio_rustls::rustls::pki_types::ServerName;
use tracing::debug;

use super::cri::v1::{self, ContainerState};
use super::cri::{Client, Container};
use super::logs::{self, End, LogOptions};
use super::namespace::Namespace;
use super::{Settings, probes, spec, state};
use crate::api::ApiError;
use crate::api::document::{at, items, name, text};
use crate::api::pod::containers;

/// How often to check whether a container still runs while a client follows its output.
const INTERVAL: Duration = Duration::from_secs(1);

/// A connection to the streaming server of containerd.
pub trait Connection: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Connection for T {}

/// Which streams of a process a client wants to use.
#[derive(Debug, Clone, Copy, Default)]
pub struct Streams {
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
    pub tty: bool,
}

/// What a client wants to do with a Pod. Containers are identified by name, or empty if the Pod
/// only has one.
#[derive(Debug, Clone)]
pub enum Session {
    Exec {
        container: String,
        command: Vec<String>,
        streams: Streams,
    },
    Attach {
        container: String,
        streams: Streams,
    },
    PortForward,
}

/// Reaches the containers of this node.
#[derive(Clone)]
pub struct Access {
    client: Client,
    pods: PathBuf,
    namespace: Option<Namespace>,
    /// Limits how many threads read logs. The operations of the datastore need some as well.
    readers: Arc<Semaphore>,
}

/// How many clients can read logs at the same time.
const MAX_READERS: usize = 200;

impl Access {
    /// Must be called in an asynchronous context.
    pub fn new(settings: &Settings) -> Self {
        let data = settings.data_dir.join("agent");
        Self {
            client: Client::new(&settings.state_dir.join("containerd.sock")),
            pods: data.join("pods"),
            readers: Arc::new(Semaphore::new(MAX_READERS)),
            namespace: settings.rootless.then(|| Namespace {
                state: settings.state_dir.clone(),
                data,
                // Only needed to create the namespace.
                slirp: PathBuf::new(),
            }),
        }
    }

    /// Read the output of a container. The channel ends with the output.
    pub async fn logs(
        &self,
        pod: &Value,
        container: &str,
        options: LogOptions,
        stopping: watch::Receiver<bool>,
    ) -> Result<mpsc::Receiver<Vec<u8>>, ApiError> {
        let container = choose(pod, container)?;
        let Ok(permit) = self.readers.clone().try_acquire_owned() else {
            let message = "too many clients read logs, try again later";
            return Err(ApiError::new(429, "TooManyRequests", message));
        };
        let directory = self.pods.join(spec::uid(pod));
        let (attempt, running) = match self.find(pod, container, options.previous).await {
            Ok(Container { status, .. }) => {
                let attempt = state::attempt(&status);
                (attempt, is_running(&status).then_some(status.id))
            }
            // The container of a finished Pod can be gone to free space, but its output stays.
            Err(error) => {
                let attempt = last_attempt(pod, container, options.previous);
                let attempt = attempt
                    .filter(|attempt| logs::file(&directory, container, *attempt).exists())
                    .ok_or(error)?;
                (attempt, None)
            }
        };
        let path = logs::file(&directory, container, attempt);
        let has_ended = Arc::new(AtomicBool::new(running.is_none()));
        let (sender, receiver) = mpsc::channel(4);
        if options.follow
            && let Some(id) = running
        {
            let (client, has_ended) = (self.client.clone(), has_ended.clone());
            // This task must not keep the channel open.
            let sender = sender.downgrade();
            tokio::spawn(async move {
                while sender.upgrade().is_some_and(|sender| !sender.is_closed()) {
                    sleep(INTERVAL).await;
                    // After an error, for example while containerd restarts, try again.
                    if let Ok(status) = client.container_status(&id).await
                        && !status.is_some_and(|status| is_running(&status))
                    {
                        // The last lines can arrive after the end of the container.
                        sleep(INTERVAL / 4).await;
                        has_ended.store(true, Ordering::Relaxed);
                        return;
                    }
                }
            });
        }
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let state = || {
                if sender.is_closed() || *stopping.borrow() {
                    End::Abort
                } else if has_ended.load(Ordering::Relaxed) {
                    End::Finish
                } else {
                    End::Wait
                }
            };
            let send = |piece| sender.blocking_send(piece).is_ok();
            if let Err(error) = logs::read(&path, &options, send, state) {
                debug!("cannot read {}: {error}", path.display());
            }
        });
        Ok(receiver)
    }

    /// Prepare a session. Returns a connection to containerd and the path to request there.
    pub async fn open(
        &self,
        pod: &Value,
        session: Session,
    ) -> Result<(Box<dyn Connection>, String), ApiError> {
        let url = match session {
            Session::Exec {
                container,
                command,
                streams,
            } => {
                let id = self.running(pod, &container).await?;
                self.client.exec(id, command, streams).await
            }
            Session::Attach { container, streams } => {
                let id = self.running(pod, &container).await?;
                self.client.attach(id, streams).await
            }
            Session::PortForward => {
                let sandboxes = self.client.sandboxes(Some(spec::uid(pod))).await;
                let sandbox = sandboxes
                    .map_err(unavailable)?
                    .into_iter()
                    .find(|sandbox| sandbox.state() == v1::PodSandboxState::SandboxReady);
                let sandbox = sandbox.ok_or_else(|| {
                    ApiError::bad_request(format!("pod {:?} does not run", name(pod)))
                })?;
                self.client.port_forward(sandbox.id).await
            }
        };
        let url = url.map_err(unavailable)?;
        let (port, path) = split_url(&url)
            .ok_or_else(|| ApiError::internal(&io::Error::other("unexpected URL")))?;
        let address = SocketAddr::from(([127, 0, 0, 1], port));
        let connection = connect(self.namespace.as_ref(), address).await;
        let connection = connection.map_err(|error| ApiError::internal(&error))?;
        Ok((connection, path.to_owned()))
    }

    /// Connect to a server in a Pod.
    pub async fn reach(&self, address: SocketAddr, tls: bool) -> io::Result<Box<dyn Connection>> {
        let connection = connect(self.namespace.as_ref(), address).await?;
        if !tls {
            return Ok(connection);
        }
        let name = ServerName::from(address.ip());
        Ok(Box::new(probes::tls().connect(name, connection).await?))
    }

    async fn running(&self, pod: &Value, container: &str) -> Result<String, ApiError> {
        let container = choose(pod, container)?;
        let found = self.find(pod, container, false).await?;
        if is_running(&found.status) {
            Ok(found.status.id)
        } else {
            let pod = name(pod);
            let message = format!("container {container:?} in pod {pod:?} does not run");
            Err(ApiError::bad_request(message))
        }
    }

    /// Find the latest container with a name, or the one before.
    async fn find(
        &self,
        pod: &Value,
        container: &str,
        previous: bool,
    ) -> Result<Container, ApiError> {
        let observed = self.client.observe(spec::uid(pod)).await;
        let mut containers = observed
            .map_err(unavailable)?
            .containers
            .into_iter()
            .filter(|other| {
                let metadata = other.status.metadata.as_ref();
                metadata.is_some_and(|metadata| metadata.name == container)
            });
        containers.nth(previous.into()).ok_or_else(|| {
            let pod_name = name(pod);
            let message = if previous {
                format!("previous terminated container {container:?} in pod {pod_name:?} not found")
            } else {
                let reason = [
                    "initContainerStatuses",
                    "containerStatuses",
                    "ephemeralContainerStatuses",
                ]
                .into_iter()
                .flat_map(|list| items(at(pod, &["status", list])))
                .find(|status| status["name"] == container)
                .map_or("", |status| text(status, &["state", "waiting", "reason"]));
                let reason = if reason.is_empty() { "Pending" } else { reason };
                format!("container {container:?} in pod {pod_name:?} is waiting to start: {reason}")
            };
            ApiError::bad_request(message)
        })
    }
}

/// The attempt of a container that ended, according to the status of its Pod.
fn last_attempt(pod: &Value, container: &str, previous: bool) -> Option<u32> {
    if !["Succeeded", "Failed"].contains(&text(pod, &["status", "phase"])) {
        return None;
    }
    let status = ["containerStatuses", "initContainerStatuses"]
        .iter()
        .flat_map(|list| items(at(pod, &["status", list])))
        .find(|status| status["name"] == container)?;
    let restarts: u32 = status["restartCount"].as_u64()?.try_into().ok()?;
    restarts.checked_sub(previous.into())
}

fn is_running(status: &v1::ContainerStatus) -> bool {
    status.state() == ContainerState::ContainerRunning
}

fn unavailable(status: tonic::Status) -> ApiError {
    let message = format!("the container runtime reports: {}", status.message());
    ApiError::new(503, "ServiceUnavailable", message)
}

/// Check the name of a container. It can be left out if there is only one.
fn choose<'a>(pod: &'a Value, container: &str) -> Result<&'a str, ApiError> {
    let names = |list: &str| -> Vec<&str> {
        let containers = items(at(pod, &["spec", list])).iter();
        containers
            .map(|container| text(container, &["name"]))
            .collect()
    };
    let regular = names("containers");
    let pod_name = name(pod);
    if container.is_empty() {
        return match regular.as_slice() {
            [single] => Ok(single),
            several => Err(ApiError::bad_request(format!(
                "a container name must be specified for pod {pod_name}, choose one of: [{}]",
                several.join(" ")
            ))),
        };
    }
    let mut names = containers(pod).map(|container| text(container, &["name"]));
    names.find(|name| *name == container).ok_or_else(|| {
        ApiError::bad_request(format!(
            "container {container} is not valid for pod {pod_name}"
        ))
    })
}

/// Split a URL like `http://127.0.0.1:1234/exec/token` into port and path.
fn split_url(url: &str) -> Option<(u16, &str)> {
    let rest = url.strip_prefix("http://")?;
    let (address, _) = rest.split_once('/')?;
    let port = address.rsplit_once(':')?.1.parse().ok()?;
    Some((port, &rest[address.len()..]))
}

/// Connect to an address that Pods and containerd use. For a regular user, it is only reachable in
/// the namespace of the containers.
pub(super) async fn connect(
    namespace: Option<&Namespace>,
    address: SocketAddr,
) -> io::Result<Box<dyn Connection>> {
    let Some(namespace) = namespace else {
        return Ok(Box::new(TcpStream::connect(address).await?));
    };
    let (own, other) = std::os::unix::net::UnixStream::pair()?;
    let mut child = tokio::process::Command::from(namespace.connect(address)?)
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(other)))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    own.set_nonblocking(true)?;
    let mut own = UnixStream::from_std(own)?;
    // The helper sends one byte as soon as it is connected.
    if own.read_exact(&mut [0]).await.is_err() {
        let mut message = String::new();
        if let Some(mut errors) = child.stderr.take() {
            errors.read_to_string(&mut message).await?;
        }
        child.wait().await?;
        let message = message.trim();
        let message = message.strip_prefix("error: ").unwrap_or(message);
        return Err(io::Error::other(message.to_owned()));
    }
    // It ends together with the connection.
    tokio::spawn(async move { child.wait().await });
    Ok(Box::new(own))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn containers_are_chosen_by_name() {
        let mut pod = json!({"metadata": {"name": "web"}, "spec": {
            "initContainers": [{"name": "init"}], "containers": [{"name": "a"}],
            "ephemeralContainers": [{"name": "debug"}],
        }});
        assert_eq!(choose(&pod, ""), Ok("a"));
        assert_eq!(choose(&pod, "init"), Ok("init"));
        assert_eq!(choose(&pod, "debug"), Ok("debug"));
        assert_eq!(choose(&pod, "b").map_err(|error| error.code), Err(400));
        pod["spec"]["containers"] = json!([{"name": "a"}, {"name": "b"}]);
        let error = choose(&pod, "").expect_err("ambiguous");
        assert!(error.message.ends_with("choose one of: [a b]"), "{error:?}");
    }

    #[test]
    fn finished_pods_know_their_last_containers() {
        let mut pod = json!({"status": {
            "phase": "Running",
            "containerStatuses": [{"name": "a", "restartCount": 2}, {"name": "b", "restartCount": 0}],
        }});
        assert_eq!(last_attempt(&pod, "a", false), None);
        pod["status"]["phase"] = "Failed".into();
        assert_eq!(last_attempt(&pod, "a", false), Some(2));
        assert_eq!(last_attempt(&pod, "a", true), Some(1));
        assert_eq!(last_attempt(&pod, "b", true), None);
    }

    #[test]
    fn urls_have_a_port_and_a_path() {
        assert_eq!(
            split_url("http://127.0.0.1:1234/exec/x"),
            Some((1234, "/exec/x"))
        );
        assert_eq!(split_url("http://127.0.0.1/exec"), None);
    }
}
