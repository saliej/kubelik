//! Client for the container runtime interface (CRI).

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Uri};
use tonic::{Request, Status};
use tower::service_fn;

#[expect(clippy::all, clippy::pedantic, rustdoc::all, reason = "generated code")]
pub(super) mod v1 {
    tonic::include_proto!("runtime.v1");
}

use super::access::Streams;
use crate::tree::Size;
use crate::usage::{ContainerCounter, Counter};
use v1::image_service_client::ImageServiceClient;
use v1::runtime_service_client::RuntimeServiceClient;

/// Everything except pulling images and stopping containers should be fast.
const TIMEOUT: Duration = Duration::from_secs(120);
/// Statuses of many containers can be larger than the default limit of 4 MiB.
const MAX_MESSAGE: usize = 16 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct Client {
    runtime: RuntimeServiceClient<Channel>,
    images: ImageServiceClient<Channel>,
}

/// What exists in the runtime for one Pod.
#[derive(Debug, Default, Clone)]
pub(super) struct Observed {
    /// The newest one comes first.
    pub(super) sandboxes: Vec<v1::PodSandbox>,
    /// The newest one of each name comes first.
    pub(super) containers: Vec<Container>,
}

#[derive(Debug, Clone)]
pub(super) struct Container {
    pub(super) sandbox: String,
    pub(super) status: v1::ContainerStatus,
}

/// Labels with these names are also used by other tools, such as `crictl`.
pub(super) const POD_UID: &str = "io.kubernetes.pod.uid";
pub(super) const POD_NAME: &str = "io.kubernetes.pod.name";
pub(super) const POD_NAMESPACE: &str = "io.kubernetes.pod.namespace";
pub(super) const CONTAINER_NAME: &str = "io.kubernetes.container.name";

fn with_timeout<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.set_timeout(TIMEOUT);
    request
}

fn image_spec(image: &str) -> Option<v1::ImageSpec> {
    Some(v1::ImageSpec {
        image: image.to_owned(),
        ..Default::default()
    })
}

/// The changed files of all containers with the same name.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Layers {
    attempt: u32,
    pub(super) latest: Size,
    /// Those of containers that ended before.
    pub(super) earlier: Size,
}

impl Client {
    /// Prepare a connection. It is established with the first request, and again after a failure.
    pub(super) fn new(socket: &Path) -> Self {
        let socket = socket.to_owned();
        // The address is required but not used.
        let endpoint = Endpoint::from_static("http://localhost");
        let channel = endpoint.connect_with_connector_lazy(service_fn(move |_: Uri| {
            let socket = socket.clone();
            async move { UnixStream::connect(socket).await.map(TokioIo::new) }
        }));
        Self {
            runtime: RuntimeServiceClient::new(channel.clone())
                .max_decoding_message_size(MAX_MESSAGE),
            images: ImageServiceClient::new(channel).max_decoding_message_size(MAX_MESSAGE),
        }
    }

    pub(super) async fn version(&self) -> Result<String, Status> {
        let request = with_timeout(v1::VersionRequest::default());
        let version = self.runtime.clone().version(request).await?.into_inner();
        Ok(format!(
            "{}://{}",
            version.runtime_name, version.runtime_version
        ))
    }

    /// The conditions that are not fulfilled, or nothing if the runtime is ready.
    pub(super) async fn problems(&self) -> Result<Vec<String>, Status> {
        let request = with_timeout(v1::StatusRequest::default());
        let status = self.runtime.clone().status(request).await?.into_inner();
        let conditions = status.status.unwrap_or_default().conditions;
        Ok(conditions
            .into_iter()
            .filter(|condition| {
                !condition.status
                    && ["RuntimeReady", "NetworkReady"].contains(&condition.r#type.as_str())
            })
            .map(|condition| format!("{}: {}", condition.r#type, condition.message))
            .collect())
    }

    /// All sandboxes, or those of one Pod. The newest one comes first.
    pub(super) async fn sandboxes(&self, uid: Option<&str>) -> Result<Vec<v1::PodSandbox>, Status> {
        let filter = uid.map(|uid| v1::PodSandboxFilter {
            label_selector: [(POD_UID.to_owned(), uid.to_owned())].into(),
            ..Default::default()
        });
        let request = with_timeout(v1::ListPodSandboxRequest { filter });
        let response = self.runtime.clone().list_pod_sandbox(request).await?;
        let mut items = response.into_inner().items;
        items.sort_by_key(|sandbox| std::cmp::Reverse(sandbox.created_at));
        Ok(items)
    }

    pub(super) async fn observe(&self, uid: &str) -> Result<Observed, Status> {
        let sandboxes = self.sandboxes(Some(uid)).await?;
        let filter = Some(v1::ContainerFilter {
            label_selector: [(POD_UID.to_owned(), uid.to_owned())].into(),
            ..Default::default()
        });
        let mut runtime = self.runtime.clone();
        let request = with_timeout(v1::ListContainersRequest { filter });
        let list = runtime.list_containers(request).await?.into_inner();
        let mut containers = Vec::new();
        for container in list.containers {
            let request = with_timeout(v1::ContainerStatusRequest {
                container_id: container.id,
                verbose: false,
            });
            match runtime.container_status(request).await {
                Ok(response) => {
                    containers.extend(response.into_inner().status.map(|status| Container {
                        sandbox: container.pod_sandbox_id,
                        status,
                    }))
                }
                // Removed in the meantime.
                Err(status) if status.code() == tonic::Code::NotFound => {}
                Err(status) => return Err(status),
            }
        }
        containers.sort_by_key(|container| std::cmp::Reverse(container.status.created_at));
        Ok(Observed {
            sandboxes,
            containers,
        })
    }

    /// What all running containers have used so far.
    pub(super) async fn container_usage(&self) -> Result<Vec<ContainerCounter>, Status> {
        let request = with_timeout(v1::ListContainerStatsRequest::default());
        let response = self.runtime.clone().list_container_stats(request).await?;
        let counters = response.into_inner().stats.into_iter().filter_map(|stats| {
            let mut attributes = stats.attributes?;
            // The runtime also lists containers that do not run, without numbers.
            let (cpu, memory) = (stats.cpu?, stats.memory?);
            Some(ContainerCounter {
                id: attributes.id,
                pod: attributes.labels.remove(POD_UID)?,
                name: attributes.labels.remove(CONTAINER_NAME)?,
                counter: Counter {
                    time: cpu.timestamp,
                    cpu: cpu.usage_core_nano_seconds?.value,
                    memory: memory.working_set_bytes?.value,
                },
            })
        });
        Ok(counters.collect())
    }

    /// How much the containers changed in the files of their images, by the UID of the Pod and the
    /// name of the container.
    pub(super) async fn changed_files(&self) -> Result<HashMap<(String, String), Layers>, Status> {
        let request = with_timeout(v1::ListContainerStatsRequest::default());
        let response = self.runtime.clone().list_container_stats(request).await?;
        let mut sizes: HashMap<_, Layers> = HashMap::new();
        for stats in response.into_inner().stats {
            let mut attributes = stats.attributes.unwrap_or_default();
            let layer = stats.writable_layer.unwrap_or_default();
            let size = Size {
                bytes: layer.used_bytes.map_or(0, |size| size.value),
                files: layer.inodes_used.map_or(0, |files| files.value),
            };
            if let Some(uid) = attributes.labels.remove(POD_UID)
                && let Some(name) = attributes.labels.remove(CONTAINER_NAME)
            {
                let attempt = attributes.metadata.map_or(0, |metadata| metadata.attempt);
                let layers = sizes.entry((uid, name)).or_default();
                if attempt >= layers.attempt {
                    layers.earlier = layers.earlier + layers.latest;
                    (layers.attempt, layers.latest) = (attempt, size);
                } else {
                    layers.earlier = layers.earlier + size;
                }
            }
        }
        Ok(sizes)
    }

    pub(super) async fn images(&self) -> Result<Vec<v1::Image>, Status> {
        let request = with_timeout(v1::ListImagesRequest::default());
        let response = self.images.clone().list_images(request).await?;
        Ok(response.into_inner().images)
    }

    /// The names and IDs of the images of all containers.
    pub(super) async fn used_images(&self) -> Result<Vec<String>, Status> {
        let request = with_timeout(v1::ListContainersRequest::default());
        let response = self.runtime.clone().list_containers(request).await?;
        let mut used = Vec::new();
        for container in response.into_inner().containers {
            // The list does not show images mounted as volumes.
            if let Some(status) = self.container_status(&container.id).await? {
                let mounted = status.mounts.into_iter().filter_map(|mount| mount.image);
                used.extend(mounted.map(|image| image.image));
            }
            used.push(container.image.unwrap_or_default().image);
            used.push(container.image_ref);
            used.push(container.image_id);
        }
        Ok(used)
    }

    pub(super) async fn remove_image(&self, image: &str) -> Result<(), Status> {
        let request = with_timeout(v1::RemoveImageRequest {
            image: image_spec(image),
        });
        ignore_missing(self.images.clone().remove_image(request).await)
    }

    /// The status of a container. `None` if it does not exist anymore.
    pub(super) async fn container_status(
        &self,
        id: &str,
    ) -> Result<Option<v1::ContainerStatus>, Status> {
        let request = with_timeout(v1::ContainerStatusRequest {
            container_id: id.to_owned(),
            verbose: false,
        });
        match self.runtime.clone().container_status(request).await {
            Ok(response) => Ok(response.into_inner().status),
            Err(status) if status.code() == tonic::Code::NotFound => Ok(None),
            Err(status) => Err(status),
        }
    }

    /// The memory that a container uses now, in bytes.
    pub(super) async fn memory_usage(&self, id: &str) -> Result<Option<u64>, Status> {
        let request = with_timeout(v1::ContainerStatsRequest {
            container_id: id.to_owned(),
        });
        let response = self.runtime.clone().container_stats(request).await?;
        let stats = response.into_inner().stats;
        let memory = stats.and_then(|stats| stats.memory);
        Ok(memory
            .and_then(|memory| memory.usage_bytes)
            .map(|usage| usage.value))
    }

    /// Change the resources of a running container.
    pub(super) async fn update_resources(
        &self,
        id: &str,
        linux: v1::LinuxContainerResources,
    ) -> Result<(), Status> {
        let request = with_timeout(v1::UpdateContainerResourcesRequest {
            container_id: id.to_owned(),
            linux: Some(linux),
            ..Default::default()
        });
        self.runtime
            .clone()
            .update_container_resources(request)
            .await?;
        Ok(())
    }

    /// Let the runtime write to a new file after the old one was moved.
    pub(super) async fn reopen_log(&self, id: &str) -> Result<(), Status> {
        let request = with_timeout(v1::ReopenContainerLogRequest {
            container_id: id.to_owned(),
        });
        self.runtime.clone().reopen_container_log(request).await?;
        Ok(())
    }

    /// Prepare a command. Returns the URL where it is started.
    pub(super) async fn exec(
        &self,
        container_id: String,
        cmd: Vec<String>,
        streams: Streams,
    ) -> Result<String, Status> {
        let request = with_timeout(v1::ExecRequest {
            container_id,
            cmd,
            tty: streams.tty,
            stdin: streams.stdin,
            stdout: streams.stdout,
            stderr: streams.stderr,
        });
        Ok(self.runtime.clone().exec(request).await?.into_inner().url)
    }

    /// Run a command until it ends.
    pub(super) async fn run(
        &self,
        id: &str,
        cmd: Vec<String>,
        limit: Duration,
    ) -> Result<v1::ExecSyncResponse, Status> {
        let request = Request::new(v1::ExecSyncRequest {
            container_id: id.to_owned(),
            cmd,
            timeout: limit.as_secs().try_into().unwrap_or(i64::MAX),
        });
        Ok(self.runtime.clone().exec_sync(request).await?.into_inner())
    }

    pub(super) async fn attach(
        &self,
        container_id: String,
        streams: Streams,
    ) -> Result<String, Status> {
        let request = with_timeout(v1::AttachRequest {
            container_id,
            stdin: streams.stdin,
            tty: streams.tty,
            stdout: streams.stdout,
            stderr: streams.stderr,
        });
        Ok(self.runtime.clone().attach(request).await?.into_inner().url)
    }

    pub(super) async fn port_forward(&self, pod_sandbox_id: String) -> Result<String, Status> {
        let request = with_timeout(v1::PortForwardRequest {
            pod_sandbox_id,
            port: Vec::new(),
        });
        let response = self.runtime.clone().port_forward(request).await?;
        Ok(response.into_inner().url)
    }

    /// Create the sandbox of a Pod with a runtime. An empty `handler` stands for the default one.
    pub(super) async fn run_sandbox(
        &self,
        config: v1::PodSandboxConfig,
        handler: String,
    ) -> Result<String, Status> {
        let request = with_timeout(v1::RunPodSandboxRequest {
            config: Some(config),
            runtime_handler: handler,
        });
        let response = self.runtime.clone().run_pod_sandbox(request).await?;
        Ok(response.into_inner().pod_sandbox_id)
    }

    /// The address of a sandbox. Empty if it uses the network of the host.
    pub(super) async fn sandbox_address(&self, id: &str) -> Result<String, Status> {
        let request = with_timeout(v1::PodSandboxStatusRequest {
            pod_sandbox_id: id.to_owned(),
            verbose: false,
        });
        let response = self.runtime.clone().pod_sandbox_status(request).await?;
        let status = response.into_inner().status.unwrap_or_default();
        Ok(status.network.unwrap_or_default().ip)
    }

    pub(super) async fn stop_sandbox(&self, id: &str) -> Result<(), Status> {
        let request = with_timeout(v1::StopPodSandboxRequest {
            pod_sandbox_id: id.to_owned(),
        });
        ignore_missing(self.runtime.clone().stop_pod_sandbox(request).await)
    }

    /// Remove a stopped sandbox and its containers.
    pub(super) async fn remove_sandbox(&self, id: &str) -> Result<(), Status> {
        let request = with_timeout(v1::RemovePodSandboxRequest {
            pod_sandbox_id: id.to_owned(),
        });
        ignore_missing(self.runtime.clone().remove_pod_sandbox(request).await)
    }

    pub(super) async fn create_container(
        &self,
        sandbox: &str,
        config: v1::ContainerConfig,
        sandbox_config: v1::PodSandboxConfig,
    ) -> Result<String, Status> {
        let request = with_timeout(v1::CreateContainerRequest {
            pod_sandbox_id: sandbox.to_owned(),
            config: Some(config),
            sandbox_config: Some(sandbox_config),
        });
        let response = self.runtime.clone().create_container(request).await?;
        Ok(response.into_inner().container_id)
    }

    pub(super) async fn start_container(&self, id: &str) -> Result<(), Status> {
        let request = with_timeout(v1::StartContainerRequest {
            container_id: id.to_owned(),
        });
        self.runtime.clone().start_container(request).await?;
        Ok(())
    }

    /// Ask a container to stop, and kill it after `seconds`.
    pub(super) async fn stop_container(&self, id: &str, seconds: i64) -> Result<(), Status> {
        let request = Request::new(v1::StopContainerRequest {
            container_id: id.to_owned(),
            timeout: seconds,
        });
        ignore_missing(self.runtime.clone().stop_container(request).await)
    }

    pub(super) async fn remove_container(&self, id: &str) -> Result<(), Status> {
        let request = with_timeout(v1::RemoveContainerRequest {
            container_id: id.to_owned(),
        });
        ignore_missing(self.runtime.clone().remove_container(request).await)
    }

    pub(super) async fn image(&self, image: &str) -> Result<Option<v1::Image>, Status> {
        let request = with_timeout(v1::ImageStatusRequest {
            image: image_spec(image),
            verbose: false,
        });
        let response = self.images.clone().image_status(request).await?;
        Ok(response.into_inner().image)
    }

    /// Download an image with the first credentials that work. This can take a long time.
    pub(super) async fn pull(&self, image: &str, logins: &[v1::AuthConfig]) -> Result<(), Status> {
        let mut result = Err(Status::internal("no attempt"));
        let attempts = logins.iter().cloned().map(Some);
        // Without credentials, the registry can still allow the download.
        let anonymous = logins.is_empty().then_some(None);
        for auth in attempts.chain(anonymous) {
            let request = Request::new(v1::PullImageRequest {
                image: image_spec(image),
                auth,
                ..Default::default()
            });
            result = self.images.clone().pull_image(request).await.map(drop);
            if result.is_ok() {
                break;
            }
        }
        result
    }

    pub(super) async fn events(
        &self,
    ) -> Result<tonic::Streaming<v1::ContainerEventResponse>, Status> {
        let request = Request::new(v1::GetEventsRequest {});
        let response = self.runtime.clone().get_container_events(request).await?;
        Ok(response.into_inner())
    }
}

fn ignore_missing<T>(result: Result<T, Status>) -> Result<(), Status> {
    match result {
        Err(status) if status.code() != tonic::Code::NotFound => Err(status),
        _ => Ok(()),
    }
}
