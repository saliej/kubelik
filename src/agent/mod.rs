//! The node agent, which runs Pods with containerd.

mod access;
mod certificates;
mod charts;
mod containerd;
mod credentials;
mod cri;
mod logs;
pub mod namespace;
mod netlink;
mod node;
pub mod payload;
mod policy;
mod pressure;
mod probes;
mod proxy;
mod reset;
mod residue;
mod resize;
mod spec;
mod state;
mod storage;
mod sub_path;
mod usage;
mod volumes;
mod worker;

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::future::join_all;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tracing::{error, info, warn};

use crate::api::document::{self, at, text};
use crate::api::{
    ApiError, CLUSTER_TRUST_BUNDLES, CONFIG_MAPS, Filter, PERSISTENT_VOLUME_CLAIMS,
    POD_CERTIFICATE_REQUESTS, PODS, Registry, SECRETS, Scope,
};
use crate::auth::Issuer;
use crate::controllers::changed_since;
use crate::datastore::{Revision, StoreError};
use crate::kubeconfig;
use crate::telemetry::Telemetry;
use crate::usage::Meter;
pub use access::{Access, Connection, Session, Streams};
use charts::Helm;
use containerd::Runtime;
use cri::{Client, POD_NAME, POD_NAMESPACE, POD_UID};
pub use logs::LogOptions;
use namespace::Namespace;
pub(crate) use node::STARTING;
use payload::Payload;
use pressure::Eviction;
pub(crate) use pressure::disk_limits;
use proxy::Proxy;
pub use reset::reset;
pub use residue::residue;
use worker::{Identity, Worker};

/// Contains the volumes, in the data directory.
pub const VOLUMES: &str = "storage";
const RETRY: Duration = Duration::from_secs(5);
/// How many seconds Pods get to stop when the machine shuts down, and then those that are critical
/// for the system. systemd waits longer than both together.
const HALT_LIMITS: [(bool, i64); 2] = [(false, 50), (true, 10)];
/// Pods with at least this priority are critical.
const CRITICAL: i64 = 2_000_000_000;

/// Asks the agent to stop all Pods. It answers when they are gone.
pub type HaltRequest = oneshot::Sender<()>;

type Error = Box<dyn std::error::Error + Send + Sync>;

/// How to run the agent.
pub struct Settings {
    pub node_name: String,
    /// The address of the API server.
    pub address: IpAddr,
    pub api_port: u16,
    /// Use this node for Services with the type `LoadBalancer`.
    pub load_balancer: bool,
    pub data_dir: PathBuf,
    /// Files that must not survive a reboot.
    pub state_dir: PathBuf,
    pub payload: Payload<'static>,
    /// Run containers in namespaces of a regular user.
    pub rootless: bool,
    /// Receives how much the containers use.
    pub meter: Arc<Meter>,
    pub telemetry: Arc<Telemetry>,
}

/// What all workers share.
struct Node {
    name: String,
    registry: Arc<Registry>,
    client: Client,
    /// Issues the tokens of Pods.
    tokens: Arc<Issuer>,
    /// See [`Runtime::address`].
    address: watch::Receiver<IpAddr>,
    /// Contains a directory for each Pod.
    pods: PathBuf,
    /// Contains a directory for each volume from kubelik.
    storage: PathBuf,
    /// The resources of this machine.
    capacity: Value,
    systemd: bool,
    namespace: Option<Namespace>,
    /// Held while a Pod selects ports in the namespace of a regular user.
    host_ports: tokio::sync::Mutex<()>,
    /// Held while a worker decides about a resize.
    allocation: tokio::sync::Mutex<()>,
    /// See [`Runtime::protected`].
    protected: watch::Receiver<Revision>,
    /// Images that are never removed, because the machine may have no other source.
    kept_images: Vec<String>,
    /// Why Pods have to end, by their UID.
    evictions: Mutex<HashMap<String, Eviction>>,
    /// Tells that there are new ones, or that one of the values below changed.
    evicting: Notify,
    /// Whether finished Pods should leave nothing but their logs.
    needs_space: AtomicBool,
    /// Whether the node has too little free space on the disk, or too little memory. Then it does
    /// not start more Pods.
    low_disk: AtomicBool,
    low_memory: AtomicBool,
}

impl Node {
    fn new(
        registry: &Arc<Registry>,
        tokens: &Arc<Issuer>,
        settings: &Settings,
        runtime: &Runtime,
        kept_images: Vec<String>,
    ) -> Self {
        Self {
            name: settings.node_name.clone(),
            registry: registry.clone(),
            client: Client::new(&runtime.socket()),
            tokens: tokens.clone(),
            address: runtime.address.subscribe(),
            pods: runtime.data.join("pods"),
            storage: settings.data_dir.join(VOLUMES),
            capacity: node::capacity(&settings.data_dir),
            systemd: runtime.uses_systemd(),
            namespace: runtime.namespace.clone(),
            host_ports: tokio::sync::Mutex::default(),
            allocation: tokio::sync::Mutex::default(),
            protected: runtime.protected.subscribe(),
            kept_images,
            evictions: Mutex::default(),
            evicting: Notify::new(),
            needs_space: AtomicBool::new(false),
            low_disk: AtomicBool::new(false),
            low_memory: AtomicBool::new(false),
        }
    }

    fn evictions(&self) -> MutexGuard<'_, HashMap<String, Eviction>> {
        self.evictions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn address(&self) -> IpAddr {
        *self.address.borrow()
    }
}

/// Wait until the server stops.
async fn stopped(stopping: &mut watch::Receiver<bool>) {
    // An error means that the server is already gone.
    let _ = stopping.wait_for(|stopping| *stopping).await;
}

/// Run a datastore operation without blocking other tasks.
async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, Error> {
    let result = tokio::task::spawn_blocking(operation).await?;
    result.map_err(|error| error.message.into())
}

/// Run Pods until the server stops. Their containers continue without the agent, unless the server
/// asks to stop them. `listeners` receives sockets where Pods find the API.
pub async fn run(
    registry: Arc<Registry>,
    tokens: Arc<Issuer>,
    settings: Settings,
    listeners: mpsc::Sender<TcpListener>,
    mut halting: oneshot::Receiver<HaltRequest>,
    stopping: watch::Receiver<bool>,
) {
    let mut end = stopping.clone();
    let mut supervisor = None;
    let mut ready = None;
    // Dropping the set ends the task.
    let mut network = JoinSet::new();
    let work = async {
        let runtime = match prepare(&registry, &settings).await {
            Ok(runtime) => runtime,
            Err(error) => {
                error!("the agent cannot run pods: {error}");
                report_failure(&registry, &settings, &error).await;
                return;
            }
        };
        let mut proxy = Proxy::new(registry.clone(), runtime.clone(), &settings, listeners);
        // Pods should find a complete network. Later attempts report the reason if this fails.
        let _ = proxy.update().await;
        network.spawn(proxy.run());
        let address = runtime.address.clone();
        network.spawn(node::follow_address(settings.address, address));
        supervisor = Some(tokio::spawn(runtime.clone().supervise(stopping)));
        ready = Some(runtime.clone());
        // Workers have no state that matters, so that starting again is always possible.
        loop {
            let Err(error) = work(registry.clone(), tokens.clone(), &settings, &runtime).await;
            error!("the agent has to start again: {error}");
            report_failure(&registry, &settings, &error).await;
            sleep(RETRY).await;
        }
    };
    // This also ends the workers, so that nothing starts again.
    let halt = tokio::select! {
        () = work => None,
        () = stopped(&mut end) => None,
        Ok(done) = &mut halting => Some(done),
    };
    if let Some(done) = halt {
        if let Some(runtime) = &ready
            && let Err(error) = halt_pods(&registry, &tokens, &settings, runtime).await
        {
            error!("cannot stop all pods: {error}");
        }
        let _ = done.send(());
        stopped(&mut end).await;
    }
    if let Some(supervisor) = supervisor {
        let _ = supervisor.await;
    }
}

/// Stop all Pods in order of their importance.
async fn halt_pods(
    registry: &Arc<Registry>,
    tokens: &Arc<Issuer>,
    settings: &Settings,
    runtime: &Runtime,
) -> Result<(), Error> {
    let node = Node::new(registry, tokens, settings, runtime, Vec::new());
    let node = Arc::new(node);
    {
        let (registry, name) = (registry.clone(), settings.node_name.clone());
        let reason = "the node is shutting down";
        blocking(move || node::set_ready(&registry, &name, Err(reason))).await?;
    }
    let mut pods = list(&node, &settings.node_name).await?;
    pods.retain(|pod| !["Succeeded", "Failed"].contains(&text(pod, &["status", "phase"])));
    for (is_critical, limit) in HALT_LIMITS {
        let priority = |pod: &Value| at(pod, &["spec", "priority"]).as_i64().unwrap_or(0);
        let group = pods
            .iter()
            .filter(|pod| (priority(pod) >= CRITICAL) == is_critical);
        let stops = group.map(|pod| {
            let worker = Worker::new(node.clone(), Identity::of(pod), Arc::default());
            async move {
                // Stopping the network of a Pod takes a moment as well.
                let time = Duration::from_secs(limit.unsigned_abs() + 5);
                match timeout(time, worker.halt(pod, limit)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => warn!("cannot stop pod {}: {error}", document::name(pod)),
                    Err(_) => warn!("pod {} does not stop", document::name(pod)),
                }
            }
        });
        join_all(stops).await;
    }
    Ok(())
}

async fn report_failure(registry: &Arc<Registry>, settings: &Settings, error: &Error) {
    let (registry, name) = (registry.clone(), settings.node_name.clone());
    let message = error.to_string();
    let update = move || node::set_ready(&registry, &name, Err(&message));
    if let Err(error) = blocking(update).await {
        error!("cannot update the node: {error}");
    }
}

/// Create the node and everything that containerd needs.
async fn prepare(registry: &Arc<Registry>, settings: &Settings) -> Result<Runtime, Error> {
    let (registry, name) = (registry.clone(), settings.node_name.clone());
    blocking(move || node::register(&registry, &name)).await?;
    let runtime = Runtime::prepare(settings).await?;
    // Otherwise it could answer the first questions instead of the new one.
    runtime.stop_leftovers().await;
    Ok(runtime)
}

/// Manage Pods until something unexpected happens.
async fn work(
    registry: Arc<Registry>,
    tokens: Arc<Issuer>,
    settings: &Settings,
    runtime: &Runtime,
) -> Result<Infallible, Error> {
    let name = settings.node_name.clone();
    let client = Client::new(&runtime.socket());
    let version = runtime.wait_until_ready(&client).await?;
    let images = runtime
        .import_images(&settings.data_dir.join("images"))
        .await?;
    let node = Arc::new(Node::new(&registry, &tokens, settings, runtime, images));
    describe(&node, &name, &version).await?;
    info!("node {name} runs pods with {version}");

    let (events, containers) = mpsc::channel(100);
    // Dropping the set ends the tasks.
    let mut tasks = JoinSet::new();
    tasks.spawn(node::keep_alive(registry, client.clone(), name.clone()));
    {
        // Somebody can delete the node, and then nothing would run any more.
        let (node, name, version) = (node.clone(), name.clone(), version.clone());
        tasks.spawn(async move {
            loop {
                sleep(RETRY).await;
                if let Err(error) = return_node(&node, &name, &version).await {
                    warn!("cannot register the node again: {error}");
                }
            }
        });
    }
    tasks.spawn(forward_events(client.clone(), events));
    {
        let (meter, telemetry) = (settings.meter.clone(), settings.telemetry.clone());
        tasks.spawn(async move { match usage::measure(client, meter, telemetry).await {} });
    }
    {
        let (node, name) = (node.clone(), name.clone());
        tasks.spawn(async move {
            let mut address = node.address.clone();
            while address.changed().await.is_ok() {
                if let Err(error) = describe(&node, &name, &version).await {
                    warn!("cannot update the node: {error}");
                }
            }
        });
    }
    runtime.stop_helm();
    let helm = Helm {
        registry: Arc::new(node.registry.for_manager("helm-controller")),
        program: runtime.program("helm"),
        host: kubeconfig::reachable(settings.address).to_string(),
        directory: runtime.data.join("helm"),
        kubeconfig: settings.data_dir.join("admin.kubeconfig"),
    };
    tokio::select! {
        result = charts::run(helm) => result,
        result = storage::provide(node.clone()) => result,
        result = storage::measure(node.clone()) => result,
        result = pressure::watch(node.clone()) => result,
        result = manage(node, name, containers) => result,
    }
}

/// Register the node again if it is missing.
async fn return_node(node: &Arc<Node>, name: &str, version: &str) -> Result<(), Error> {
    let (registry, own_name) = (node.registry.clone(), name.to_owned());
    if blocking(move || node::exists(&registry, &own_name)).await? {
        return Ok(());
    }
    describe(node, name, version).await
}

async fn describe(node: &Arc<Node>, name: &str, version: &str) -> Result<(), Error> {
    let (node, name, version) = (node.clone(), name.to_owned(), version.to_owned());
    blocking(move || {
        if !node::exists(&node.registry, &name)? {
            node::register(&node.registry, &name)?;
        }
        node::describe(
            &node.registry,
            &name,
            node.address(),
            &node.capacity,
            &version,
        )
    })
    .await
}

/// Report the Pods whose containers change. An empty UID means that events can have been missed.
async fn forward_events(client: Client, changes: mpsc::Sender<String>) {
    loop {
        match client.events().await {
            Ok(mut stream) => {
                if changes.send(String::new()).await.is_err() {
                    return;
                }
                while let Ok(Some(event)) = stream.message().await {
                    let sandbox = event.pod_sandbox_status.unwrap_or_default();
                    let uid = sandbox.metadata.unwrap_or_default().uid;
                    if changes.send(uid).await.is_err() {
                        return;
                    }
                }
            }
            Err(status) => warn!("cannot receive container events: {}", status.message()),
        }
        sleep(RETRY).await;
    }
}

/// Keep a worker for each Pod of this node, and for everything that earlier Pods left behind.
async fn manage(
    node: Arc<Node>,
    name: String,
    mut containers: mpsc::Receiver<String>,
) -> Result<Infallible, Error> {
    let mut workers: HashMap<String, Arc<Notify>> = HashMap::new();
    let mut tasks = JoinSet::new();
    // The Pods of the tasks.
    let mut running: HashMap<tokio::task::Id, String> = HashMap::new();
    let mut revisions = node.registry.store().revisions();
    let mut address = node.address.clone();
    let mut position = 0;
    // The version of each Pod that its worker was told about.
    let mut versions: HashMap<String, String> = HashMap::new();
    let mut has_changes = true;
    let mut look_for_leftovers = true;
    loop {
        if has_changes {
            // Later changes cause another round.
            position = *revisions.borrow_and_update();
            let mut found = HashMap::new();
            for pod in list(&node, &name).await? {
                let version = text(&pod, &["metadata", "resourceVersion"]).to_owned();
                found.insert(Identity::of(&pod), version);
            }
            if look_for_leftovers {
                for sandbox in node.client.sandboxes(None).await? {
                    let label = |key: &str| sandbox.labels.get(key).cloned().unwrap_or_default();
                    let identity = Identity {
                        namespace: label(POD_NAMESPACE),
                        name: label(POD_NAME),
                        uid: label(POD_UID),
                    };
                    if !identity.uid.is_empty() {
                        found.entry(identity).or_default();
                    }
                }
                look_for_leftovers = false;
            }
            for uid in workers.keys() {
                if !found.keys().any(|identity| identity.uid == *uid) {
                    // The worker notices that its Pod is gone.
                    workers[uid].notify_one();
                }
            }
            for (identity, version) in found {
                let uid = identity.uid.clone();
                let changes = workers.entry(uid.clone()).or_insert_with(|| {
                    let changes = Arc::new(Notify::new());
                    let worker = Worker::new(node.clone(), identity, changes.clone());
                    let owner = uid.clone();
                    let task = tasks.spawn(async move {
                        worker.run().await;
                        owner
                    });
                    running.insert(task.id(), uid.clone());
                    changes
                });
                if versions.get(&uid) != Some(&version) {
                    versions.insert(uid, version);
                    changes.notify_one();
                }
            }
        }

        has_changes = false;
        tokio::select! {
            changed = revisions.changed() => {
                changed?;
                let (registry, after) = (node.registry.clone(), position);
                let check = move || {
                    let (pods, position) = changed_since(&registry, &[&PODS], after)?;
                    // Changes after the first check can be seen twice, which does no harm.
                    let resources = [
                        &CONFIG_MAPS,
                        &SECRETS,
                        &PERSISTENT_VOLUME_CLAIMS,
                        &CLUSTER_TRUST_BUNDLES,
                        &POD_CERTIFICATE_REQUESTS,
                    ];
                    let (configuration, _) = changed_since(&registry, &resources, after)?;
                    Ok::<_, StoreError>((pods, configuration, position))
                };
                match tokio::task::spawn_blocking(check).await? {
                    Ok((pods, configuration, current)) => {
                        has_changes = pods;
                        position = current;
                        if configuration {
                            // Workers know whether their Pod uses the changed objects.
                            workers.values().for_each(|changes| changes.notify_one());
                        }
                    }
                    // The history was compacted. A list has the current state.
                    Err(_) => {
                        has_changes = true;
                        workers.values().for_each(|changes| changes.notify_one());
                    }
                }
            }
            // Statuses and variables of containers contain it.
            Ok(()) = address.changed() => {
                workers.values().for_each(|changes| changes.notify_one());
            }
            () = node.evicting.notified() => {
                workers.values().for_each(|changes| changes.notify_one());
            }
            Some(uid) = containers.recv() => {
                if uid.is_empty() {
                    has_changes = true;
                    look_for_leftovers = true;
                    workers.values().for_each(|changes| changes.notify_one());
                } else if let Some(changes) = workers.get(&uid) {
                    changes.notify_one();
                }
            }
            Some(result) = tasks.join_next_with_id() => match result {
                Ok((id, uid)) => {
                    running.remove(&id);
                    workers.remove(&uid);
                    versions.remove(&uid);
                    // It can have failed. Then, its Pod needs another one.
                    has_changes = true;
                }
                Err(error) => {
                    warn!("a pod worker failed: {error}");
                    // The others continue. This one gets a successor after a while.
                    if let Some(uid) = running.remove(&error.id()) {
                        let task = tasks.spawn(async move {
                            sleep(RETRY).await;
                            uid
                        });
                        drop(task);
                    }
                }
            },
        }
    }
}

async fn list(node: &Node, name: &str) -> Result<Vec<Value>, Error> {
    let (registry, name) = (node.registry.clone(), name.to_owned());
    blocking(move || {
        let scope = Scope {
            resource: &PODS,
            namespace: None,
        };
        let filter = Filter::parse(&PODS, "", &format!("spec.nodeName={name}"))?;
        Ok(registry.list(&scope, &filter)?.0)
    })
    .await
}

/// The directory for files that must not survive a reboot. `None` if a regular user has none.
pub fn state_dir(rootless: bool) -> Option<PathBuf> {
    let parent = if rootless {
        std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)?
    } else {
        PathBuf::from("/run")
    };
    parent.is_absolute().then(|| parent.join("kubelik"))
}
