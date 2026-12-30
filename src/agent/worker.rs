//! Runs one Pod. Every Pod has its own worker, so that slow operations do not delay others.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration as StdDuration;

use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use tokio::sync::{Notify, watch};
use tokio::time::{sleep, timeout};
use tracing::{debug, warn};

use super::certificates;
use super::cri::v1::{self, ContainerState};
use super::cri::{Container, Observed};
use super::namespace::Port;
use super::pressure::{self, Eviction};
use super::probes::{self, HealthMap, Monitor, Target};
use super::resize;
use super::spec::{self, Context};
use super::state::{self, Backoff, Facts, Step};
use super::volumes::{self, Objects};
use super::{Error, Node, blocking, containerd, credentials, logs, namespace};
use crate::api::document::{at, is_deleting, items, name, now_timestamp, parse_timestamp, text};
use crate::api::pod::containers;
use crate::api::{
    DeleteOptions, FieldValidation, Filter, NETWORK_POLICIES, PODS, Part, PatchType,
    RUNTIME_CLASSES, Registry, SERVICES, Scope,
};
use crate::controllers::{EventKind, host_ports, record};
use crate::files;

const COMPONENT: &str = "kubelet";
const RETRY: StdDuration = StdDuration::from_secs(5);
/// The delay after an error that somebody has to fix, for example a missing ConfigMap.
const CONFIGURATION_RETRY: Duration = Duration::seconds(10);
/// How long the rules for the connections of a Pod can take before the attempt starts again.
const RULES_TIMEOUT: StdDuration = StdDuration::from_secs(5);
/// Hooks that run after the start have no limit upstream, but nothing should block forever.
const HOOK_LIMIT: StdDuration = StdDuration::from_secs(3600);
const CONFIGURATION_ERROR: &str = "CreateContainerConfigError";
/// Workers check their Pod this often even if no change was reported.
const RESYNC: StdDuration = StdDuration::from_secs(60);
/// The most seconds that Pods get to stop when they use too much.
const EVICTION_GRACE: i64 = 10;
/// The largest part of a termination message that is kept, as in upstream Kubernetes.
const MAX_MESSAGE: u64 = 4096;

/// Identifies a Pod. Another Pod can have the same name later.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Identity {
    pub(super) namespace: String,
    pub(super) name: String,
    pub(super) uid: String,
}

impl Identity {
    pub(super) fn of(pod: &Value) -> Self {
        let get = |key: &str| text(pod, &["metadata", key]).to_owned();
        Self {
            namespace: get("namespace"),
            name: get("name"),
            uid: get("uid"),
        }
    }

    fn scope(&self) -> Scope {
        Scope {
            resource: &PODS,
            namespace: Some(self.namespace.clone()),
        }
    }
}

/// Record an event about a Pod. Failures are not important enough to stop the caller.
pub(super) async fn send_event(
    registry: &Arc<Registry>,
    pod: &Value,
    kind: EventKind,
    reason: &'static str,
    message: String,
) {
    let (registry, pod) = (registry.clone(), pod.clone());
    let result = blocking(move || {
        record(&registry, &pod, COMPONENT, kind, reason, &message);
        Ok(())
    });
    if let Err(error) = result.await {
        debug!("cannot record an event: {error}");
    }
}

pub(super) struct Worker {
    node: Arc<Node>,
    identity: Identity,
    changes: Arc<Notify>,
    /// The delay until a sandbox is created again.
    sandboxes: Backoff,
    /// The delay until a container starts again, by container name.
    restarts: HashMap<String, Backoff>,
    /// The delay until an image is downloaded again, and the credentials that failed, by image name.
    pulls: HashMap<String, (Backoff, Vec<v1::AuthConfig>)>,
    /// Ended containers that `restarts` already takes into account.
    seen: HashSet<String>,
    /// Why containers do not run, by container name.
    waiting: HashMap<String, (String, String)>,
    /// The probes of running containers, by container ID.
    monitors: HashMap<String, Monitor>,
    /// The sandbox whose address the firewall knows.
    protected: Option<String>,
    /// Containers whose hook for their end was already run.
    ending: Mutex<HashSet<String>>,
    /// What was already removed after the end of the Pod.
    removed: Remains,
    /// Why a resize waits for room on the node.
    pending: Option<resize::Pending>,
    /// Why the runtime could not change the resources of a container.
    resize_error: Option<String>,
    /// The reason and generation of the last event about a waiting resize.
    pending_event: Option<(&'static str, i64)>,
    /// When a container that started again after a resize can try again.
    resize_wake: Option<OffsetDateTime>,
    /// What the worker gave running containers, by container ID.
    applied: Mutex<HashMap<String, resize::Applied>>,
}

/// What a finished Pod no longer needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Remains {
    Nothing,
    Volumes,
    /// Everything but the logs.
    Containers,
}

/// The seconds that containers get to stop.
/// The longest time to stop, about 30 years. The runtime counts in nanoseconds.
const MAX_GRACE: i64 = 1_000_000_000;

fn grace_period(pod: &Value) -> i64 {
    let grace = at(pod, &["spec", "terminationGracePeriodSeconds"]).as_i64();
    grace.unwrap_or(30).clamp(0, MAX_GRACE)
}

/// How many seconds are left, where one that has begun counts. Nothing should stop too early.
fn seconds_until(time: OffsetDateTime) -> i64 {
    let left = time - OffsetDateTime::now_utc() + Duration::nanoseconds(999_999_999);
    left.whole_seconds().max(0)
}

/// The time at which a Pod has to end.
fn deadline(pod: &Value) -> Option<OffsetDateTime> {
    let seconds = at(pod, &["spec", "activeDeadlineSeconds"]).as_i64()?;
    let start = parse_timestamp(text(pod, &["status", "startTime"]))?;
    start.checked_add(Duration::seconds(seconds))
}

fn earliest(a: Option<OffsetDateTime>, b: Option<OffsetDateTime>) -> Option<OffsetDateTime> {
    a.into_iter().chain(b).min()
}

/// What the worker does after a pass.
enum Next {
    Wait(Option<OffsetDateTime>),
    /// The Pod is gone.
    Stop,
}

impl Worker {
    pub(super) fn new(node: Arc<Node>, identity: Identity, changes: Arc<Notify>) -> Self {
        Self {
            node,
            identity,
            changes,
            protected: None,
            sandboxes: Backoff::default(),
            restarts: HashMap::new(),
            pulls: HashMap::new(),
            seen: HashSet::new(),
            waiting: HashMap::new(),
            monitors: HashMap::new(),
            ending: Mutex::default(),
            removed: Remains::Nothing,
            pending: None,
            resize_error: None,
            pending_event: None,
            resize_wake: None,
            applied: Mutex::default(),
        }
    }

    pub(super) async fn run(mut self) {
        loop {
            let delay = match self.sync().await {
                Ok(Next::Stop) => return,
                Ok(Next::Wait(None)) => RESYNC,
                Ok(Next::Wait(Some(time))) => {
                    let delay = time - OffsetDateTime::now_utc();
                    StdDuration::try_from(delay).unwrap_or_default().min(RESYNC)
                }
                Err(error) => {
                    let Identity {
                        namespace, name, ..
                    } = &self.identity;
                    warn!("pod {namespace}/{name}: {error}");
                    RETRY
                }
            };
            tokio::select! {
                () = self.changes.notified() => {}
                () = sleep(delay) => {}
            }
        }
    }

    /// Read the Pod. `None` if it does not exist anymore.
    async fn pod(&self) -> Result<Option<Value>, Error> {
        let (registry, identity) = (self.node.registry.clone(), self.identity.clone());
        blocking(
            move || match registry.get(&identity.scope(), &identity.name) {
                Ok(pod) => Ok(Some(pod).filter(|pod| spec::uid(pod) == identity.uid)),
                Err(error) if error.code == 404 => Ok(None),
                Err(error) => Err(error),
            },
        )
        .await
    }

    async fn event(&self, pod: &Value, kind: EventKind, reason: &'static str, message: String) {
        send_event(&self.node.registry, pod, kind, reason, message).await;
    }

    fn directory(&self) -> PathBuf {
        self.node.pods.join(&self.identity.uid)
    }

    fn context<'a>(
        &'a self,
        pod: &'a Value,
        address: &str,
        (objects, network): (Objects, spec::Network),
    ) -> Context<'a> {
        Context {
            pod,
            directory: self.directory(),
            host_address: self.node.address().to_string(),
            pod_address: address.to_owned(),
            capacity: &self.node.capacity,
            systemd: self.node.systemd,
            resolver: match &self.node.namespace {
                Some(_) => format!("nameserver {}\n", namespace::RESOLVER),
                None => spec::host_resolver(),
            },
            namespace: self.node.namespace.as_ref(),
            objects,
            network,
            tokens: self.node.tokens.clone(),
        }
    }

    /// Get the objects that the Pod uses, and what it has to know about Services.
    async fn objects(&self, pod: &Value) -> Result<(Objects, spec::Network), Error> {
        let (registry, pod) = (self.node.registry.clone(), pod.clone());
        let directory = self.directory();
        blocking(move || {
            // Before the objects, so that issued certificates are seen at once.
            certificates::request(&registry, &pod, &directory, OffsetDateTime::now_utc());
            let scope = Scope {
                resource: &SERVICES,
                namespace: None,
            };
            let services = registry.list(&scope, &Filter::default())?.0;
            let network = spec::Network::new(&pod, services);
            Ok((Objects::load(&registry, &pod)?, network))
        })
        .await
    }

    /// Create the files of the Pod, and check the variables of a container.
    async fn configure<'a>(
        &'a self,
        pod: &'a Value,
        container: &Value,
        observed: &Observed,
    ) -> Result<Context<'a>, String> {
        let address = self.address(pod, observed).await;
        let address = address.map_err(|error| error.to_string())?;
        let objects = self.objects(pod).await.map_err(|error| error.to_string())?;
        let context = self.context(pod, &address, objects);
        // Volumes with many files take a while, in which everything else has to go on.
        tokio::task::block_in_place(|| spec::prepare(&context))
            .map_err(|error| error.to_string())?;
        tokio::task::block_in_place(|| spec::environment(&context, container))?;
        Ok(context)
    }

    /// Limit the size of the files with the output of running containers.
    async fn rotate_logs(&self, observed: &Observed) {
        for container in &observed.containers {
            let (status, Some(metadata)) = (&container.status, &container.status.metadata) else {
                continue;
            };
            if status.state() != ContainerState::ContainerRunning {
                continue;
            }
            let path = logs::file(&self.directory(), &metadata.name, metadata.attempt);
            let result = match logs::rotate(&path) {
                Ok(true) => self.node.client.reopen_log(&status.id).await,
                Ok(false) => Ok(()),
                Err(error) => Err(tonic::Status::unknown(error.to_string())),
            };
            if let Err(status) = result {
                warn!("cannot rotate {}: {}", path.display(), status.message());
            }
        }
    }

    /// Update the files that come from API objects and the Pod itself, and tokens that expire soon.
    async fn refresh(&self, pod: &Value, observed: &Observed) -> Result<(), Error> {
        let mut containers = observed.containers.iter();
        let is_running = containers
            .any(|container| container.status.state() == ContainerState::ContainerRunning);
        if !is_running || volumes::generated(pod).next().is_none() {
            return Ok(());
        }
        let address = self.address(pod, observed).await?;
        let context = self.context(pod, &address, self.objects(pod).await?);
        for volume in volumes::generated(pod) {
            // Running containers keep the files of objects that were deleted.
            if let Err(error) = volumes::write(&context, volume) {
                debug!("cannot update volume {}: {error}", volume["name"]);
            }
        }
        Ok(())
    }

    async fn sync(&mut self) -> Result<Next, Error> {
        let Some(pod) = self.pod().await? else {
            // Deleted without waiting for the agent, or before the agent started.
            self.stop(None).await?;
            self.clean_up().await?;
            pressure::forget(&self.node, &self.identity);
            return Ok(Next::Stop);
        };
        if is_deleting(&pod) {
            return self.delete(&self.granted(&pod)).await;
        }
        if ["Succeeded", "Failed"].contains(&text(&pod, &["status", "phase"])) {
            pressure::forget(&self.node, &self.identity);
            self.stop(None).await?;
            self.remove_remains().await?;
            return Ok(Next::Wait(None));
        }
        let eviction = self.node.evictions().get(&self.identity.uid).cloned();
        if let Some(eviction) = eviction {
            return self.evict(&self.granted(&pod), &eviction).await;
        }
        // From here on, the Pod has the resources that the node granted.
        let pod = self.allocate(&pod).await?;
        let client = &self.node.client;
        let mut observed = client.observe(&self.identity.uid).await?;
        self.count_exits(&observed);
        let deadline = deadline(&pod);
        if deadline.is_some_and(|deadline| deadline <= OffsetDateTime::now_utc()) {
            return self.exceed_deadline(&pod).await;
        }
        self.supervise(&pod, &observed).await?;
        self.resize_wake = None;
        match self.resize(&pod, &observed).await? {
            None => return Ok(Next::Wait(None)),
            Some(true) => observed = self.node.client.observe(&self.identity.uid).await?,
            Some(false) => {}
        }
        let health = self.health();
        let mut wake = earliest(deadline, self.resize_wake);
        for step in state::next_steps(&pod, &observed, &health) {
            match step {
                Step::Finish => {
                    self.waiting.clear();
                    tokio::select! {
                        result = self.stop(Some(&pod)) => result?,
                        () = self.wait_for_deletion() => return Ok(Next::Wait(None)),
                    }
                }
                Step::CreateSandbox => {
                    let now = OffsetDateTime::now_utc();
                    if let Some(time) = self.sandboxes.waits_until(now) {
                        wake = earliest(wake, Some(time));
                        continue;
                    }
                    if observed.sandboxes.is_empty() {
                        if !["", "linux"].contains(&text(&pod, &["spec", "os", "name"])) {
                            let message = "the OS field does not match the OS of the node";
                            return self.reject(&pod, "PodOSNotSupported", message).await;
                        }
                        if let Some(condition) = pressure::refuses(&self.node, &pod) {
                            let message = format!("The node had condition: [{condition}]. ");
                            return self.reject(&pod, "Evicted", &message).await;
                        }
                        if let Some(name) = spec::unsafe_sysctl(&pod) {
                            let message = format!("forbidden sysctl: {name:?} not allowlisted");
                            return self.reject(&pod, "SysctlForbidden", &message).await;
                        }
                        if self.has_port_conflict(&pod).await? {
                            let message = "a host port of the pod is already in use";
                            return self.reject(&pod, "NodePorts", message).await;
                        }
                    }
                    if let Err(error) = self.create_sandbox(&pod, &observed).await {
                        let message = format!("Failed to create pod sandbox: {error}");
                        let kind = EventKind::Warning;
                        self.event(&pod, kind, "FailedCreatePodSandBox", message)
                            .await;
                        self.sandboxes.fail(now);
                        wake = earliest(wake, self.sandboxes.waits_until(now));
                        continue;
                    }
                    self.sandboxes = Backoff::default();
                    // Continue immediately with the containers.
                    self.changes.notify_one();
                }
                Step::Start(container) => {
                    if !self.wait_for_rules(&pod, &observed).await? {
                        let time = OffsetDateTime::now_utc() + Duration::seconds(1);
                        wake = earliest(wake, Some(time));
                        break;
                    }
                    let time = self.start(&pod, container, &observed).await?;
                    wake = earliest(wake, time);
                }
            }
        }
        self.refresh(&pod, &observed).await?;
        self.rotate_logs(&observed).await;
        self.report(&pod).await?;
        Ok(Next::Wait(wake))
    }

    /// The Pod with the resources that the node granted, without granting anything new.
    fn granted(&self, pod: &Value) -> Value {
        match resize::load(&self.directory()) {
            Some(granted) => resize::view(pod, &granted),
            None => pod.clone(),
        }
    }

    /// Grant a Pod what it asks for if there is room, and return the Pod with what it has.
    async fn allocate(&mut self, pod: &Value) -> Result<Value, Error> {
        let directory = self.directory();
        let is_new = resize::load(&directory).is_none_or(|granted| granted != resize::wanted(pod));
        if !is_new {
            self.pending = None;
            self.pending_event = None;
            return Ok(self.granted(pod));
        }
        // Workers decide one after another, so that two of them cannot take the same room.
        let _decision = self.node.allocation.lock().await;
        let mut others = super::list(&self.node, &self.node.name).await?;
        others.retain(|other| {
            spec::uid(other) != self.identity.uid
                && !["Succeeded", "Failed"].contains(&text(other, &["status", "phase"]))
        });
        // Others count with what was granted to them, not with what they ask for.
        let others: Vec<_> = others
            .iter()
            .map(
                |other| match resize::load(&self.node.pods.join(spec::uid(other))) {
                    Some(granted) => resize::view(other, &granted),
                    None => other.clone(),
                },
            )
            .collect();
        let capacity = &self.node.capacity;
        let (granted, pending) =
            tokio::task::block_in_place(|| resize::allocate(&directory, pod, capacity, &others))?;
        let generation = pod["metadata"]["generation"].as_i64().unwrap_or(0);
        if let Some((reason, message)) = &pending {
            let event = (*reason, generation);
            if self.pending_event != Some(event) {
                let kind = match *reason {
                    "Infeasible" => "ResizeInfeasible",
                    _ => "ResizeDeferred",
                };
                self.event(pod, EventKind::Warning, kind, message.clone())
                    .await;
                self.pending_event = Some(event);
            }
        } else {
            self.pending_event = None;
        }
        self.pending = pending;
        Ok(resize::view(pod, &granted))
    }

    /// Give running containers the resources that were granted to them. Returns whether a
    /// container started again, or `None` if the Pod is deleted in the meantime.
    async fn resize(&mut self, pod: &Value, observed: &Observed) -> Result<Option<bool>, Error> {
        let mut problems = Vec::new();
        let mut restarted = false;
        {
            let mut applied = self.applied.lock().unwrap_or_else(PoisonError::into_inner);
            let ids: HashSet<_> = observed.containers.iter().map(|c| &c.status.id).collect();
            applied.retain(|id, _| ids.contains(id));
        }
        for container in resize::all_containers(pod) {
            let Some(latest) = observed.latest(container) else {
                continue;
            };
            let status = &latest.status;
            if !state::is_running(status) {
                continue;
            }
            let name = text(container, &["name"]);
            let applied = self.applied().get(&status.id).cloned();
            match resize::change(pod, container, status, applied.as_ref()) {
                resize::Change::None => {}
                resize::Change::Update {
                    send,
                    record,
                    is_lower,
                } => {
                    if is_lower {
                        let usage = self.node.client.memory_usage(&status.id).await;
                        let limit = send.memory_limit_in_bytes;
                        let problem = match usage {
                            Ok(Some(usage)) if usage >= limit.unsigned_abs() => Some(format!(
                                "attempting to set container {name:?} memory limit ({limit}) \
                                 below current usage ({usage})"
                            )),
                            Ok(Some(_)) => None,
                            Ok(None) => Some(format!("missing container {name:?} memory usage")),
                            Err(error) => Some(error.message().to_owned()),
                        };
                        if let Some(problem) = problem {
                            problems.push(format!("cannot decrease memory limits: {problem}"));
                            continue;
                        }
                    }
                    match self.node.client.update_resources(&status.id, send).await {
                        Ok(()) => {
                            let mut applied =
                                self.applied.lock().unwrap_or_else(PoisonError::into_inner);
                            applied.insert(status.id.clone(), record);
                        }
                        Err(error) => problems.push(format!(
                            "cannot resize container {name}: {}",
                            error.message()
                        )),
                    }
                }
                resize::Change::Restart => {
                    let message = format!("Container {name} resize requires restart");
                    self.event(pod, EventKind::Normal, "Killing", message).await;
                    let grace = grace_period(pod);
                    tokio::select! {
                        result = self.end_container(pod, container, status, observed, grace, async {}) => {
                            result?;
                        }
                        () = self.wait_for_deletion() => return Ok(None),
                    }
                    // This end is not a failure that delays the next start.
                    self.seen.insert(status.id.clone());
                    restarted = true;
                    if self.pod().await?.is_none_or(|pod| is_deleting(&pod)) {
                        return Ok(None);
                    }
                    let observed = self.node.client.observe(&self.identity.uid).await?;
                    if let Some(time) = self.start(pod, container, &observed).await? {
                        // In back-off, or the image is missing: the regular steps go on later.
                        self.resize_wake = earliest(self.resize_wake, Some(time));
                    }
                }
            }
        }
        let problem = (!problems.is_empty()).then(|| problems.join("; "));
        // The usage in the messages changes all the time.
        let without_numbers = |text: &Option<String>| {
            text.as_ref()
                .map(|text| text.replace(|c: char| c.is_ascii_digit(), ""))
        };
        if problem.is_some() && without_numbers(&problem) != without_numbers(&self.resize_error) {
            let message = problem.clone().unwrap_or_default();
            self.event(pod, EventKind::Warning, "ResizeError", message)
                .await;
        }
        self.resize_error = problem;
        Ok(Some(restarted))
    }

    fn applied(&self) -> std::sync::MutexGuard<'_, HashMap<String, resize::Applied>> {
        self.applied.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn health(&self) -> HealthMap {
        let monitors = self.monitors.iter();
        monitors
            .map(|(id, monitor)| (id.clone(), monitor.health()))
            .collect()
    }

    /// Run the probes of all running containers, and stop those that do not work.
    async fn supervise(&mut self, pod: &Value, observed: &Observed) -> Result<(), Error> {
        let mut running = HashSet::new();
        for container in containers(pod) {
            let Some(latest) = observed.latest(container) else {
                continue;
            };
            let status = &latest.status;
            if !state::is_running(status) || !probes::has_probes(container) {
                continue;
            }
            running.insert(status.id.clone());
            let Some(monitor) = self.monitors.get(&status.id) else {
                let health = state::health_of(pod, container, status, &HashMap::new());
                let target = self.target(pod, container, status, observed).await?;
                let monitor = Monitor::start(target, health, self.changes.clone());
                self.monitors.insert(status.id.clone(), monitor);
                continue;
            };
            let Some(kind) = monitor.failed() else {
                continue;
            };
            let container_name = text(container, &["name"]);
            let message =
                format!("Container {container_name} failed {kind} probe, will be restarted");
            self.event(pod, EventKind::Normal, "Killing", message).await;
            let probe = &container[format!("{kind}Probe")];
            let grace = probe["terminationGracePeriodSeconds"].as_i64();
            let grace = grace.map_or_else(|| grace_period(pod), |grace| grace.min(MAX_GRACE));
            tokio::select! {
                result = self.end_container(pod, container, status, observed, grace, async {}) => {
                    result?;
                }
                // The next pass gives it the time that the deletion allows.
                () = self.wait_for_deletion() => return Ok(()),
            }
            running.remove(&status.id);
        }
        self.monitors.retain(|id, _| running.contains(id));
        Ok(())
    }

    /// Collect what probes and hooks need to reach a container.
    async fn target(
        &self,
        pod: &Value,
        container: &Value,
        status: &v1::ContainerStatus,
        observed: &Observed,
    ) -> Result<Target, Error> {
        let address = if spec::uses_host_network(pod) && self.node.namespace.is_some() {
            // The namespace of a regular user has another address than the host.
            "127.0.0.1".to_owned()
        } else {
            self.address(pod, observed).await?
        };
        Ok(Target {
            node: self.node.clone(),
            pod: pod.clone(),
            container: container.clone(),
            id: status.id.clone(),
            address: address.parse().ok(),
            started_at: state::from_nanoseconds(status.started_at),
        })
    }

    /// Run the hook of a container for its end, wait for its turn, and stop it. All together take
    /// `grace` seconds.
    async fn end_container(
        &self,
        pod: &Value,
        container: &Value,
        status: &v1::ContainerStatus,
        observed: &Observed,
        grace: i64,
        turn: impl Future<Output = ()>,
    ) -> Result<(), Error> {
        let start = OffsetDateTime::now_utc();
        let hook = at(container, &["lifecycle", "preStop"]);
        // Shortening the time of a Pod starts this again.
        let is_first = || {
            let mut ending = self.ending.lock().unwrap_or_else(PoisonError::into_inner);
            ending.insert(status.id.clone())
        };
        if !hook.is_null() && grace > 0 && is_first() {
            let target = self.target(pod, container, status, observed).await?;
            let limit = StdDuration::from_secs(grace.unsigned_abs());
            if let Err(error) = target.act(hook, limit, true).await {
                let message = format!("PreStopHook failed: {error}");
                target.event("FailedPreStopHook", message).await;
            }
        }
        let limit = seconds_until(start.saturating_add(Duration::seconds(grace)));
        // Afterwards, the container has to stop in any case.
        let _ = timeout(StdDuration::from_secs(limit.unsigned_abs()), turn).await;
        let used = (OffsetDateTime::now_utc() - start).whole_seconds();
        // As in upstream, hooks and other containers do not take all the time from this one.
        let remaining = (grace - used).max(grace.min(2));
        Ok(self
            .node
            .client
            .stop_container(&status.id, remaining)
            .await?)
    }

    /// Whether another Pod uses the same port of the host. The scheduler avoids this, but Pods can
    /// be assigned without it.
    async fn has_port_conflict(&self, pod: &Value) -> Result<bool, Error> {
        let ports: Vec<_> = host_ports(pod).collect();
        if ports.is_empty() {
            return Ok(false);
        }
        let node_name = text(pod, &["spec", "nodeName"]);
        // Older Pods win if none of them has started yet.
        let age = |pod: &Value| {
            let metadata = &pod["metadata"];
            let created = text(metadata, &["creationTimestamp"]).to_owned();
            (created, text(metadata, &["uid"]).to_owned())
        };
        let has_priority = |other: &Value| {
            !text(other, &["status", "startTime"]).is_empty() || age(other) < age(pod)
        };
        let others = super::list(&self.node, node_name).await?;
        Ok(others.iter().any(|other| {
            spec::uid(other) != self.identity.uid
                && !["Succeeded", "Failed"].contains(&text(other, &["status", "phase"]))
                && host_ports(other).any(|port| ports.iter().any(|own| own.conflicts_with(&port)))
                && has_priority(other)
        }))
    }

    /// Refuse to run a Pod. Its controller can create another one.
    async fn reject(
        &mut self,
        pod: &Value,
        reason: &'static str,
        message: &str,
    ) -> Result<Next, Error> {
        let message = format!("Pod was rejected: {message}");
        self.event(pod, EventKind::Warning, reason, message.clone())
            .await;
        let end = json!({"phase": "Failed", "reason": reason, "message": message});
        self.report_with(pod, Some(&end)).await?;
        Ok(Next::Wait(None))
    }

    /// End a Pod that ran longer than allowed.
    async fn exceed_deadline(&mut self, pod: &Value) -> Result<Next, Error> {
        self.monitors.clear();
        self.waiting.clear();
        let message = "Pod was active on the node longer than the specified deadline";
        let kind = EventKind::Normal;
        self.event(pod, kind, "DeadlineExceeded", message.to_owned())
            .await;
        tokio::select! {
            result = self.stop(Some(pod)) => result?,
            () = self.wait_for_deletion() => return Ok(Next::Wait(None)),
        }
        let end = json!({"phase": "Failed", "reason": "DeadlineExceeded", "message": message});
        self.report_with(pod, Some(&end)).await?;
        Ok(Next::Wait(None))
    }

    /// End a Pod that uses too much.
    async fn evict(&mut self, pod: &Value, eviction: &Eviction) -> Result<Next, Error> {
        self.monitors.clear();
        self.waiting.clear();
        pressure::announce(&self.node, pod, eviction).await;
        let grace = grace_period(pod).min(EVICTION_GRACE);
        self.stop_containers(Some(pod), grace).await?;
        self.stop(None).await?;
        let end = json!({
            "phase": "Failed",
            "reason": "Evicted",
            "message": eviction.message,
            "conditions": [{
                "type": "DisruptionTarget",
                "status": "True",
                "reason": "TerminationByKubelet",
                "message": eviction.message,
                "lastTransitionTime": now_timestamp(),
            }],
        });
        let mut result = self.report_with(pod, Some(&end)).await;
        if eviction.frees_disk {
            // Without this, the datastore can be unable to store the end.
            self.clean_up().await?;
            if result.is_err() {
                result = self.report_with(pod, Some(&end)).await;
            }
        }
        result?;
        pressure::forget(&self.node, &self.identity);
        Ok(Next::Wait(None))
    }

    /// Take containers into account that ended since the last pass.
    fn count_exits(&mut self, observed: &Observed) {
        let ended = observed
            .containers
            .iter()
            .filter(|container| container.status.state() == ContainerState::ContainerExited);
        // The oldest one comes first.
        for container in ended.rev() {
            if self.seen.insert(container.status.id.clone())
                && let Some(metadata) = &container.status.metadata
            {
                let backoff = self.restarts.entry(metadata.name.clone()).or_default();
                backoff.exit(&container.status);
            }
        }
        self.seen.retain(|id| {
            let mut containers = observed.containers.iter();
            containers.any(|container| container.status.id == *id)
        });
    }

    async fn create_sandbox(&mut self, pod: &Value, observed: &Observed) -> Result<(), Error> {
        let client = &self.node.client;
        for (index, old) in observed.sandboxes.iter().enumerate() {
            client.stop_sandbox(&old.id).await?;
            // The newest one is kept, because its containers show why they ended.
            if index > 0 {
                client.remove_sandbox(&old.id).await?;
            }
        }
        let attempts = observed
            .sandboxes
            .iter()
            .filter_map(|sandbox| sandbox.metadata.as_ref());
        let attempt = attempts
            .map(|metadata| metadata.attempt + 1)
            .max()
            .unwrap_or(0);
        // Running it anyway would give the containers more rights than the user expects.
        if at(pod, &["spec", "hostUsers"]) == false {
            return Err("user namespaces (hostUsers: false) are not supported".into());
        }
        let handler = self.runtime_handler(pod).await?;
        let context = self.context(pod, "", self.objects(pod).await?);
        fs::create_dir_all(context.directory.join("logs"))?;
        let mut config = spec::sandbox(&context, attempt);
        if let Some(namespace) = &self.node.namespace {
            let _guard = self.node.host_ports.lock().await;
            let used = self.used_ports()?;
            let ports = spec::take_host_ports(&mut config, used);
            if !ports.is_empty() {
                fs::write(self.ports_file(), serde_json::to_vec(&ports)?)?;
                namespace.open_ports(&ports).await?;
            }
        }
        client
            .run_sandbox(config, handler)
            .await
            .map_err(|status| status.message().to_owned())?;
        Ok(())
    }

    /// Wait until the firewall knows the address of the Pod, so that NetworkPolicies protect it from
    /// the start. Returns whether its containers can start.
    async fn wait_for_rules(&mut self, pod: &Value, observed: &Observed) -> Result<bool, Error> {
        let sandbox = observed.active().map(|sandbox| sandbox.id.clone());
        if spec::uses_host_network(pod) || self.protected == sandbox {
            return Ok(true);
        }
        let registry = self.node.registry.clone();
        let has_policies = blocking(move || {
            let scope = Scope {
                resource: &NETWORK_POLICIES,
                namespace: None,
            };
            Ok(!registry.list(&scope, &Filter::default())?.0.is_empty())
        });
        if has_policies.await? {
            if self.address(pod, observed).await? != text(pod, &["status", "podIP"]) {
                self.report(pod).await?;
            }
            let registry = self.node.registry.clone();
            let revision = blocking(move || Ok(registry.store().revision())).await?;
            let mut protected = self.node.protected.clone();
            let rules = protected.wait_for(|protected| *protected >= revision);
            if !matches!(timeout(RULES_TIMEOUT, rules).await, Ok(Ok(_))) {
                warn!("{}: the rules for its connections are missing", name(pod));
                return Ok(false);
            }
        }
        self.protected = sandbox;
        Ok(true)
    }

    /// The name of the runtime that the Pod asks for. Empty for the default one.
    async fn runtime_handler(&self, pod: &Value) -> Result<String, Error> {
        let class_name = text(pod, &["spec", "runtimeClassName"]).to_owned();
        if class_name.is_empty() {
            return Ok(String::new());
        }
        let registry = self.node.registry.clone();
        let class = blocking(move || {
            let scope = Scope {
                resource: &RUNTIME_CLASSES,
                namespace: None,
            };
            registry.get(&scope, &class_name)
        })
        .await?;
        Ok(text(&class, &["handler"]).to_owned())
    }

    /// The ports of the host that were opened for the Pod.
    fn ports_file(&self) -> PathBuf {
        self.directory().join("ports.json")
    }

    /// The ports in the namespace of a regular user that belong to other Pods.
    fn used_ports(&self) -> Result<HashSet<i32>, Error> {
        let own = self.ports_file();
        let mut used = HashSet::new();
        for entry in fs::read_dir(&self.node.pods)? {
            let file = entry?.path().join("ports.json");
            if file != own
                && let Ok(contents) = fs::read(file)
            {
                let ports: Vec<Port> = serde_json::from_slice(&contents).unwrap_or_default();
                used.extend(ports.iter().map(|port| port.target.unwrap_or(port.number)));
            }
        }
        Ok(used)
    }

    /// Close the ports of the host. This works without the Pod, which can be deleted already.
    async fn close_ports(&self) -> Result<(), Error> {
        if let Some(namespace) = &self.node.namespace
            && let Ok(contents) = fs::read(self.ports_file())
        {
            // The file can be incomplete after a crash. The ports were not open yet in this case.
            let ports: Vec<_> = serde_json::from_slice(&contents).unwrap_or_default();
            namespace.close_ports(&ports).await?;
            fs::remove_file(self.ports_file())?;
        }
        Ok(())
    }

    /// The address of the Pod, which is that of the host if it uses its network.
    async fn address(&self, pod: &Value, observed: &Observed) -> Result<String, Error> {
        if spec::uses_host_network(pod) {
            // For a regular user, these Pods are in the namespace of all containers, and not on the
            // host itself.
            return Ok(match &self.node.namespace {
                Some(_) => namespace::ADDRESS.to_string(),
                None => self.node.address().to_string(),
            });
        }
        match observed.active() {
            Some(sandbox) => Ok(self.node.client.sandbox_address(&sandbox.id).await?),
            None => Ok(String::new()),
        }
    }

    /// Start a container unless it has to wait. Returns the time of the next attempt in this case.
    async fn start(
        &mut self,
        pod: &Value,
        container: &Value,
        observed: &Observed,
    ) -> Result<Option<OffsetDateTime>, Error> {
        let container_name = text(container, &["name"]).to_owned();
        let now = OffsetDateTime::now_utc();
        if let Some(backoff) = self.restarts.get(&container_name)
            && let Some(time) = backoff.waits_until(now)
        {
            // An earlier attempt can have left a better explanation.
            if observed
                .latest(container)
                .is_some_and(|latest| latest.status.state() == ContainerState::ContainerExited)
            {
                let message = format!(
                    "back-off {}s restarting failed container={container_name} pod={}",
                    (time - now).whole_seconds().max(1),
                    name(pod)
                );
                let is_new = !self.is_waiting(&container_name, "CrashLoopBackOff");
                if is_new {
                    self.wait(&container_name, "CrashLoopBackOff", &message);
                    let message = format!("Back-off restarting failed container {container_name}");
                    self.event(pod, EventKind::Warning, "BackOff", message)
                        .await;
                }
            }
            return Ok(Some(time));
        }

        // Without its configuration, the container does not need the image yet.
        let problem = self.configure(pod, container, observed).await.err();
        if let Some(message) = problem {
            return Ok(Some(
                self.misconfigured(pod, &container_name, message).await,
            ));
        }
        // Like upstream, the images of volumes come first.
        let volume_images = match self.volume_images(pod, container).await? {
            Ok(images) => images,
            Err(time) => return Ok(time),
        };
        let image = match self.image(pod, container).await? {
            Ok(image) => image,
            Err(time) => return Ok(time),
        };
        match self
            .launch(pod, container, observed, &image, &volume_images)
            .await
        {
            Err((CONFIGURATION_ERROR, message)) => Ok(Some(
                self.misconfigured(pod, &container_name, message).await,
            )),
            Ok(()) => {
                self.waiting.remove(&container_name);
                Ok(None)
            }
            Err((reason, message)) => {
                self.wait(&container_name, reason, &message);
                let message = format!("Error: {message}");
                self.event(pod, EventKind::Warning, "Failed", message).await;
                let backoff = self.restarts.entry(container_name).or_default();
                backoff.fail(now);
                Ok(backoff.waits_until(now))
            }
        }
    }

    /// Report a problem that repeating does not solve. Returns the time of the next attempt, which
    /// comes earlier if a ConfigMap or Secret changes.
    async fn misconfigured(
        &mut self,
        pod: &Value,
        container: &str,
        message: String,
    ) -> OffsetDateTime {
        let entry = (CONFIGURATION_ERROR.to_owned(), message);
        if self.waiting.get(container) != Some(&entry) {
            let message = format!("Error: {}", entry.1);
            self.event(pod, EventKind::Warning, "Failed", message).await;
            self.waiting.insert(container.to_owned(), entry);
        }
        OffsetDateTime::now_utc() + CONFIGURATION_RETRY
    }

    fn wait(&mut self, container: &str, reason: &str, message: &str) {
        let entry = (reason.to_owned(), message.to_owned());
        self.waiting.insert(container.to_owned(), entry);
    }

    fn is_waiting(&self, container: &str, reason: &str) -> bool {
        self.waiting
            .get(container)
            .is_some_and(|(current, _)| current == reason)
    }

    /// Whether the container waits for this reason with this message. Images of volumes have
    /// their own messages.
    fn is_waiting_for(&self, container: &str, reason: &str, message: &str) -> bool {
        self.waiting
            .get(container)
            .is_some_and(|(current, text)| current == reason && text == message)
    }

    /// Get the image of a container, and download it if necessary. The error is the time of the
    /// next attempt.
    async fn image(
        &mut self,
        pod: &Value,
        container: &Value,
    ) -> Result<Result<v1::Image, Option<OffsetDateTime>>, Error> {
        let image = text(container, &["image"]);
        let policy = text(container, &["imagePullPolicy"]);
        self.pull(pod, text(container, &["name"]), image, policy)
            .await
    }

    /// Get the images of the volumes that a container mounts, by the names of the volumes.
    async fn volume_images(
        &mut self,
        pod: &Value,
        container: &Value,
    ) -> Result<Result<HashMap<String, v1::Image>, Option<OffsetDateTime>>, Error> {
        let mut images = HashMap::new();
        for volume in spec::image_volumes(pod, container) {
            let reference = text(volume, &["image", "reference"]);
            let policy = text(volume, &["image", "pullPolicy"]);
            let container_name = text(container, &["name"]);
            match self.pull(pod, container_name, reference, policy).await? {
                Ok(image) => {
                    images.insert(text(volume, &["name"]).to_owned(), image);
                }
                Err(time) => return Ok(Err(time)),
            }
        }
        Ok(Ok(images))
    }

    /// Get an image, and download it if the policy says so. The error is the time of the next
    /// attempt.
    async fn pull(
        &mut self,
        pod: &Value,
        container_name: &str,
        image: &str,
        policy: &str,
    ) -> Result<Result<v1::Image, Option<OffsetDateTime>>, Error> {
        let client = self.node.client.clone();
        let container_name = container_name.to_owned();
        let image = image.to_owned();
        let existing = client.image(&image).await?;
        match (existing, policy) {
            (Some(existing), "IfNotPresent" | "Never") => return Ok(Ok(existing)),
            (None, "Never") => {
                let message =
                    format!("Container image {image:?} is not present with pull policy of Never");
                let reason = "ErrImageNeverPull";
                if !self.is_waiting_for(&container_name, reason, &message) {
                    self.event(pod, EventKind::Warning, reason, message.clone())
                        .await;
                    self.wait(&container_name, reason, &message);
                }
                // Somebody can import the image later.
                return Ok(Err(Some(OffsetDateTime::now_utc() + Duration::seconds(10))));
            }
            _ => {}
        }

        let now = OffsetDateTime::now_utc();
        let (objects, _) = self.objects(pod).await?;
        let (logins, missing) = credentials::find(pod, &objects, &image);
        // Waiting makes no sense if somebody fixed the credentials.
        let failed = self.pulls.get(&image).filter(|(_, used)| *used == logins);
        let next = failed.and_then(|(backoff, _)| backoff.waits_until(now));
        if let Some(time) = next {
            let message = format!("Back-off pulling image {image:?}");
            if !self.is_waiting_for(&container_name, "ImagePullBackOff", &message) {
                self.event(pod, EventKind::Normal, "BackOff", message.clone())
                    .await;
                self.wait(&container_name, "ImagePullBackOff", &message);
            }
            return Ok(Err(Some(time)));
        }
        if !missing.is_empty() {
            let message = format!(
                "Unable to retrieve some image pull secrets ({}); attempting to pull the image may \
                 not succeed.",
                missing.join(", ")
            );
            let reason = "FailedToRetrieveImagePullSecret";
            self.event(pod, EventKind::Warning, reason, message).await;
        }
        let message = format!("Pulling image {image:?}");
        self.event(pod, EventKind::Normal, "Pulling", message).await;
        let start = OffsetDateTime::now_utc();
        // Nobody needs the image if the Pod is deleted in the meantime.
        let result = tokio::select! {
            result = client.pull(&image, &logins) => result,
            () = self.wait_for_deletion() => return Ok(Err(None)),
        };
        let now = OffsetDateTime::now_utc();
        match result {
            Ok(()) => {
                self.pulls.remove(&image);
                let seconds = (now - start).as_seconds_f64();
                let message = format!("Successfully pulled image {image:?} in {seconds:.3}s");
                self.event(pod, EventKind::Normal, "Pulled", message).await;
                let image = client.image(&image).await?;
                Ok(Ok(image.ok_or("the image disappeared after its download")?))
            }
            Err(status) => {
                let message = format!("Failed to pull image {image:?}: {}", status.message());
                self.event(pod, EventKind::Warning, "Failed", message.clone())
                    .await;
                self.wait(&container_name, "ErrImagePull", &message);
                let (backoff, used) = self.pulls.entry(image).or_default();
                if *used != logins {
                    *backoff = Backoff::default();
                    *used = logins;
                }
                backoff.fail(now);
                Ok(Err(backoff.waits_until(now)))
            }
        }
    }

    /// Wait until the Pod has to end, because it is deleted or uses too much.
    async fn wait_for_deletion(&self) {
        loop {
            self.changes.notified().await;
            let is_evicted = self.node.evictions().contains_key(&self.identity.uid);
            // If this is something else, the next regular pass takes care of the change.
            if is_evicted
                || self
                    .pod()
                    .await
                    .is_ok_and(|pod| pod.is_none_or(|pod| is_deleting(&pod)))
            {
                self.changes.notify_one();
                return;
            }
        }
    }

    /// Create and start a container. The error is a reason and a message.
    async fn launch(
        &self,
        pod: &Value,
        container: &Value,
        observed: &Observed,
        image: &v1::Image,
        volume_images: &HashMap<String, v1::Image>,
    ) -> Result<(), (&'static str, String)> {
        let client = &self.node.client;
        let container_name = text(container, &["name"]);
        let sandbox = observed
            .active()
            .ok_or(("CreateContainerError", "the sandbox stopped".to_owned()))?;
        // The configuration can have changed during the download of the image.
        let context = self
            .configure(pod, container, observed)
            .await
            .map_err(|error| (CONFIGURATION_ERROR, error))?;
        let attempt = observed
            .latest(container)
            .map_or(0, |latest| state::attempt(&latest.status) + 1);
        let mut config = spec::container(&context, container, attempt, image, volume_images)
            .map_err(|error| (CONFIGURATION_ERROR, error))?;
        let target = text(container, &["targetContainerName"]);
        if !target.is_empty() {
            let target = observed.latest(&json!({"name": target}));
            let target = target.filter(|target| state::is_running(&target.status));
            let target = target.ok_or_else(|| {
                let message = "the target container does not run".to_owned();
                ("CreateContainerError", message)
            })?;
            spec::share_processes(&mut config, &target.status.id);
        }
        spec::create_message_file(&context.directory, container_name, attempt)
            .map_err(|error| ("CreateContainerError", error.to_string()))?;
        let attempt = sandbox
            .metadata
            .as_ref()
            .map_or(0, |metadata| metadata.attempt);

        // Only the previous container is interesting. Remove older ones.
        let earlier = observed.containers.iter().filter(|other| {
            let metadata = other.status.metadata.as_ref();
            metadata.is_some_and(|metadata| metadata.name == container_name)
        });
        for old in earlier.skip(1) {
            if client.remove_container(&old.status.id).await.is_ok() {
                let attempt = state::attempt(&old.status);
                logs::remove(&logs::file(&context.directory, container_name, attempt));
                let message = spec::message_file(&context.directory, container_name, attempt);
                let _ = fs::remove_file(message);
            }
        }
        let id = client
            .create_container(&sandbox.id, config, spec::sandbox(&context, attempt))
            .await
            .map_err(|status| ("CreateContainerError", status.message().to_owned()))?;
        self.applied()
            .insert(id.clone(), resize::applied(pod, container));
        let message = format!("Created container: {container_name}");
        self.event(pod, EventKind::Normal, "Created", message).await;
        client
            .start_container(&id)
            .await
            .map_err(|status| ("RunContainerError", status.message().to_owned()))?;
        let message = format!("Started container {container_name}");
        self.event(pod, EventKind::Normal, "Started", message).await;

        let hook = at(container, &["lifecycle", "postStart"]);
        if hook.is_null() {
            return Ok(());
        }
        let status = v1::ContainerStatus {
            id: id.clone(),
            ..Default::default()
        };
        let target = self.target(pod, container, &status, observed).await;
        let target = target.map_err(|error| ("PostStartHookError", error.to_string()))?;
        let result = tokio::select! {
            result = target.act(hook, HOOK_LIMIT, true) => result,
            () = self.wait_for_deletion() => Ok(None),
        };
        if let Err(error) = result {
            let message = format!("PostStartHook failed: {error}");
            target.event("FailedPostStartHook", message.clone()).await;
            // Its end is handled like any other.
            if let Err(status) = client.stop_container(&id, grace_period(pod)).await {
                warn!("cannot stop a container: {}", status.message());
            }
        }
        Ok(())
    }

    /// Update the status of the Pod with the current state of the runtime.
    async fn report(&self, pod: &Value) -> Result<(), Error> {
        self.report_with(pod, None).await
    }

    /// Like [`Self::report`], but some fields are already decided.
    async fn report_with(&self, pod: &Value, decided: Option<&Value>) -> Result<(), Error> {
        let observed = self.node.client.observe(&self.identity.uid).await?;
        let address = self.address(pod, &observed).await?;
        let messages = observed
            .containers
            .iter()
            .filter_map(|container| {
                Some((container.status.id.clone(), self.message(pod, container)?))
            })
            .collect();
        let host_address = self.node.address().to_string();
        let facts = Facts {
            host_address: &host_address,
            pod_address: &address,
            waiting: &self.waiting,
            messages: &messages,
            health: &self.health(),
            pending: self.pending.as_ref(),
            resize_error: self.resize_error.as_deref(),
            applied: &self.applied().clone(),
        };
        let mut status = state::status(pod, &observed, &facts);
        // The containers of a deleted Pod do not start again, whatever the restart policy says.
        if is_deleting(pod) && status["phase"] != "Succeeded" {
            status["phase"] = "Failed".into();
        }
        for (key, value) in decided.and_then(Value::as_object).into_iter().flatten() {
            match (status[key].as_array_mut(), value.as_array()) {
                (Some(present), Some(added)) => present.extend(added.iter().cloned()),
                _ => status[key] = value.clone(),
            }
        }
        let patch = json!({"metadata": {"uid": self.identity.uid}, "status": status});
        let (registry, identity) = (self.node.registry.clone(), self.identity.clone());
        blocking(move || {
            let result = registry.patch(
                &identity.scope(),
                &identity.name,
                Part::Status,
                PatchType::Strategic,
                &patch,
                FieldValidation::Ignore,
            );
            match result {
                // The next pass handles the deletion.
                Err(error) if ![404, 409].contains(&error.code) => Err(error),
                _ => Ok(()),
            }
        })
        .await
    }

    /// Read the termination message of the latest container with its name.
    fn message(&self, pod: &Value, container: &Container) -> Option<String> {
        if container.status.state() != ContainerState::ContainerExited {
            return None;
        }
        let written = || {
            let file = container.status.mounts.iter().find(|mount| {
                PathBuf::from(&mount.host_path).starts_with(self.directory().join("messages"))
            })?;
            let mut message = Vec::new();
            let file = fs::File::open(&file.host_path).ok()?;
            file.take(MAX_MESSAGE).read_to_end(&mut message).ok()?;
            Some(String::from_utf8_lossy(&message).into_owned())
        };
        let printed = || {
            let name = &container.status.metadata.as_ref()?.name;
            let uses_output = containers(pod).any(|container| {
                container["name"] == name.as_str()
                    && container["terminationMessagePolicy"] == "FallbackToLogsOnError"
            });
            if !uses_output || container.status.exit_code == 0 {
                return None;
            }
            let path = logs::file(&self.directory(), name, state::attempt(&container.status));
            logs::last_lines(&path).ok()
        };
        let is_useful = |message: &String| !message.is_empty();
        written()
            .filter(is_useful)
            .or_else(|| printed().filter(is_useful))
    }

    /// Stop everything. With a Pod, its containers get the time to stop that it defines.
    async fn stop(&self, pod: Option<&Value>) -> Result<(), Error> {
        let grace = pod.map_or(0, grace_period);
        self.stop_containers(pod, grace).await?;
        self.close_ports().await?;
        for sandbox in self.node.client.sandboxes(Some(&self.identity.uid)).await? {
            if sandbox.state() == v1::PodSandboxState::SandboxReady {
                self.node.client.stop_sandbox(&sandbox.id).await?;
            }
        }
        Ok(())
    }

    /// Stop the containers at the same time, and then the sidecars one after the other. The first
    /// sidecar is the last one, because the others can depend on it.
    async fn stop_containers(&self, pod: Option<&Value>, grace: i64) -> Result<(), Error> {
        let client = &self.node.client;
        let observed = client.observe(&self.identity.uid).await?;
        let find = |container: &Container| {
            let name = &container.status.metadata.as_ref()?.name;
            containers(pod?).find(|known| known["name"] == name.as_str())
        };
        let sidecars = items(at(pod.unwrap_or(&Value::Null), &["spec", "initContainers"]));
        let position = |known: Option<&Value>| {
            let name = &known?["name"];
            sidecars
                .iter()
                .rev()
                .position(|other| other["name"] == *name)
        };
        let running: Vec<_> = observed
            .containers
            .iter()
            .filter(|container| container.status.state() == ContainerState::ContainerRunning)
            .map(|container| {
                let known = find(container);
                (
                    container,
                    known,
                    position(known).map_or(0, |index| index + 1),
                )
            })
            .collect();
        // The positions of the containers that still run.
        let (left, _) = watch::channel(running.iter().map(|(.., rank)| *rank).collect::<Vec<_>>());
        let stops = running.iter().map(|(container, known, rank)| {
            let (status, left, observed) = (&container.status, &left, &observed);
            async move {
                let turn = async {
                    let is_next = |left: &Vec<usize>| left.iter().all(|other| other >= rank);
                    let _ = left.subscribe().wait_for(is_next).await;
                };
                let result = match pod.zip(*known) {
                    Some((pod, container)) => {
                        self.end_container(pod, container, status, observed, grace, turn)
                            .await
                    }
                    None => client
                        .stop_container(&status.id, grace)
                        .await
                        .map_err(Error::from),
                };
                left.send_modify(|left| {
                    if let Some(index) = left.iter().position(|other| other == rank) {
                        left.swap_remove(index);
                    }
                });
                result
            }
        });
        let results = futures_util::future::join_all(stops).await;
        results.into_iter().collect()
    }

    /// Stop a Pod that is being deleted, and confirm that it is gone.
    async fn delete(&mut self, pod: &Value) -> Result<Next, Error> {
        self.monitors.clear();
        pressure::forget(&self.node, &self.identity);
        let observed = self.node.client.observe(&self.identity.uid).await?;
        let running = observed
            .containers
            .iter()
            .filter(|container| container.status.state() == ContainerState::ContainerRunning);
        for container in running {
            let metadata = container.status.metadata.as_ref();
            let container = metadata.map_or("", |metadata| metadata.name.as_str());
            let message = format!("Stopping container {container}");
            self.event(pod, EventKind::Normal, "Killing", message).await;
        }
        let deadline = parse_timestamp(text(pod, &["metadata", "deletionTimestamp"]));
        let remaining = deadline.map_or(0, seconds_until).min(MAX_GRACE);
        tokio::select! {
            result = self.stop_containers(Some(pod), remaining) => result?,
            // The time to stop can be shortened in the meantime.
            () = self.wait_for_shorter(pod) => {
                self.changes.notify_one();
                return Ok(Next::Wait(None));
            }
        }
        self.stop(None).await?;
        // With finalizers, this can run again after the containers are gone.
        if !["Succeeded", "Failed"].contains(&text(pod, &["status", "phase"])) {
            self.report(pod).await?;
        }
        self.clean_up().await?;

        let (registry, identity) = (self.node.registry.clone(), self.identity.clone());
        blocking(move || {
            let options = DeleteOptions {
                grace_period_seconds: Some(0),
                uid: Some(identity.uid.clone()),
                ..DeleteOptions::default()
            };
            match registry.delete(&identity.scope(), &identity.name, &options) {
                Err(error) if ![404, 409].contains(&error.code) => Err(error),
                _ => Ok(()),
            }
        })
        .await?;
        // With finalizers, the object can still exist.
        match self.pod().await? {
            Some(_) => Ok(Next::Wait(None)),
            None => Ok(Next::Stop),
        }
    }

    /// Stop the containers because the machine shuts down. Their Pod gets at most `limit` seconds.
    pub(super) async fn halt(&self, pod: &Value, limit: i64) -> Result<(), Error> {
        let observed = self.node.client.observe(&self.identity.uid).await?;
        let mut containers = observed.containers.iter();
        if !containers.any(|container| container.status.state() == ContainerState::ContainerRunning)
        {
            return self.stop(None).await;
        }
        let message = "Stopping containers because the node shuts down".to_owned();
        self.event(pod, EventKind::Normal, "Killing", message).await;
        let grace = grace_period(pod).min(limit);
        self.stop_containers(Some(pod), grace).await?;
        self.stop(None).await?;
        // These start again after the boot. The others must not count as successful only because
        // their containers ended cleanly.
        let starts_again = at(pod, &["spec", "restartPolicy"]) == "Always";
        let end = (!starts_again && !is_deleting(pod)).then(|| {
            json!({
                "phase": "Failed",
                "reason": "Terminated",
                "message": "Pod was terminated in response to imminent node shutdown.",
            })
        });
        self.report_with(pod, end.as_ref()).await
    }

    async fn wait_for_shorter(&self, pod: &Value) {
        let path = ["metadata", "deletionTimestamp"];
        loop {
            self.changes.notified().await;
            if let Ok(current) = self.pod().await
                && current.is_none_or(|current| at(&current, &path) != at(pod, &path))
            {
                return;
            }
        }
    }

    /// Remove what a finished Pod does not need. Its containers also show how it ended, so that they
    /// only go if the disk is almost full.
    async fn remove_remains(&mut self) -> Result<(), Error> {
        let needs_space = self.node.needs_space.load(Ordering::Relaxed);
        let wanted = if needs_space {
            Remains::Containers
        } else {
            Remains::Volumes
        };
        if self.removed >= wanted {
            return Ok(());
        }
        if needs_space {
            self.remove_sandboxes().await?;
        }
        for name in ["volumes", files::SUB_PATHS] {
            let directory = self.directory().join(name);
            if directory.exists() {
                self.remove_directory(directory, &[]).await?;
            }
        }
        self.removed = wanted;
        Ok(())
    }

    async fn remove_sandboxes(&self) -> Result<(), Error> {
        for sandbox in self.node.client.sandboxes(Some(&self.identity.uid)).await? {
            self.node.client.stop_sandbox(&sandbox.id).await?;
            self.node.client.remove_sandbox(&sandbox.id).await?;
        }
        Ok(())
    }

    /// Remove everything that belongs to the Pod.
    async fn clean_up(&self) -> Result<(), Error> {
        self.close_ports().await?;
        self.remove_sandboxes().await?;
        let cgroups = spec::cgroups(&self.identity.uid, self.node.systemd);
        self.remove_directory(self.directory(), &cgroups).await
    }

    async fn remove_directory(&self, directory: PathBuf, cgroups: &[String]) -> Result<(), Error> {
        if let Some(namespace) = self.node.namespace.clone() {
            let cgroups = cgroups.to_vec();
            let remove = move || namespace.remove(&directory, &cgroups);
            return Ok(tokio::task::spawn_blocking(remove).await??);
        }
        if !cgroups.is_empty() {
            containerd::remove_cgroups(cgroups, self.node.systemd).await;
        }
        let remove = move || {
            files::unmount_own(&directory)?;
            files::remove_tree(&directory)
        };
        Ok(tokio::task::spawn_blocking(remove).await??)
    }
}
