//! Decides what a Pod needs next, and describes its state. Nothing here has side effects.

use std::collections::HashMap;

use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

use super::cri::v1::{ContainerState, ContainerStatus, PodSandbox, PodSandboxState};
use super::cri::{Container, Observed};
use super::probes::{Health, HealthMap};
use super::resize;
use crate::api::document::{at, items, now_timestamp, text};

const FIRST_DELAY: i64 = 10;
const MAX_DELAY: i64 = 300;
/// A container that ran this long is healthy, so that its next restart is not delayed.
const HEALTHY_AFTER: Duration = Duration::minutes(10);

/// Delays repeated attempts, longer each time.
#[derive(Debug, Clone, Default)]
pub(super) struct Backoff {
    failures: u32,
    not_before: Option<OffsetDateTime>,
}

impl Backoff {
    pub(super) fn fail(&mut self, now: OffsetDateTime) {
        self.failures += 1;
        self.not_before = Some(now + self.delay());
    }

    /// Record the end of a container. The first restart is immediate.
    pub(super) fn exit(&mut self, status: &ContainerStatus) {
        let finished = from_nanoseconds(status.finished_at);
        // The start is zero if the program could not start at all.
        let has_run = status.started_at > 0;
        if has_run && finished - from_nanoseconds(status.started_at) >= HEALTHY_AFTER {
            self.failures = 0;
        }
        self.not_before = (self.failures > 0).then(|| finished + self.delay());
        self.failures += 1;
    }

    pub(super) fn delay(&self) -> Duration {
        let exponent = self.failures.saturating_sub(1).min(10);
        Duration::seconds((FIRST_DELAY << exponent).min(MAX_DELAY))
    }

    /// The time of the next attempt if it is in the future.
    pub(super) fn waits_until(&self, now: OffsetDateTime) -> Option<OffsetDateTime> {
        self.not_before.filter(|time| *time > now)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Step<'a> {
    /// Create a sandbox. All containers of earlier ones have ended.
    CreateSandbox,
    /// Start a container in the current sandbox.
    Start(&'a Value),
    /// Everything has ended and nothing will start again.
    Finish,
}

/// Whether a container of `initContainers` keeps running next to the others.
fn is_sidecar(container: &Value) -> bool {
    container["restartPolicy"] == "Always"
}

fn restart_policy<'a>(pod: &'a Value, container: &'a Value) -> &'a str {
    match text(container, &["restartPolicy"]) {
        "" => text(pod, &["spec", "restartPolicy"]),
        policy => policy,
    }
}

pub(super) fn is_running(status: &ContainerStatus) -> bool {
    status.state() == ContainerState::ContainerRunning
}

/// Whether a container ended in a way that is final.
fn is_final(pod: &Value, container: &Value, status: &ContainerStatus) -> bool {
    status.state() == ContainerState::ContainerExited
        && match restart_policy(pod, container) {
            "Never" => true,
            "OnFailure" => status.exit_code == 0,
            _ => false,
        }
}

impl Observed {
    /// The sandbox that can run containers.
    pub(super) fn active(&self) -> Option<&PodSandbox> {
        let sandbox = self.sandboxes.first()?;
        (sandbox.state() == PodSandboxState::SandboxReady).then_some(sandbox)
    }

    pub(super) fn latest(&self, container: &Value) -> Option<&Container> {
        self.containers.iter().find(|existing| {
            let metadata = existing.status.metadata.as_ref();
            metadata.is_some_and(|metadata| container["name"] == metadata.name.as_str())
        })
    }

    /// The latest container with this name in the active sandbox. Init containers run again in a
    /// new sandbox.
    fn latest_active(&self, container: &Value) -> Option<&Container> {
        let sandbox = self.active()?;
        self.latest(container)
            .filter(|existing| existing.sandbox == sandbox.id)
    }
}

/// Find out what has to happen now. Nothing if the Pod only has to wait.
pub(super) fn next_steps<'a>(
    pod: &'a Value,
    observed: &Observed,
    health: &HealthMap,
) -> Vec<Step<'a>> {
    let mut steps = regular_steps(pod, observed, health);
    if observed.active().is_none() || steps.contains(&Step::Finish) {
        return steps;
    }
    // These also help to find out why the others do not start. They run only once.
    let reported = items(at(pod, &["status", "ephemeralContainerStatuses"]));
    let debugging = items(at(pod, &["spec", "ephemeralContainers"]))
        .iter()
        .filter(|container| {
            let has_run =
                |old: &Value| old["name"] == container["name"] && old["containerID"] != "";
            let is_new = match observed.latest(container) {
                Some(latest) => latest.status.state() == ContainerState::ContainerCreated,
                None => true,
            };
            is_new
                && !reported
                    .iter()
                    .any(|old| has_run(old) && !old["containerID"].is_null())
        });
    steps.extend(debugging.map(Step::Start));
    steps
}

/// The steps for everything except the containers for debugging.
fn regular_steps<'a>(pod: &'a Value, observed: &Observed, health: &HealthMap) -> Vec<Step<'a>> {
    let main = items(at(pod, &["spec", "containers"]));
    let init = items(at(pod, &["spec", "initContainers"]));

    let all_final = main.iter().all(|container| {
        observed
            .latest(container)
            .is_some_and(|existing| is_final(pod, container, &existing.status))
    });
    if all_final {
        return vec![Step::Finish];
    }
    if observed.active().is_none() {
        return match has_failed_init(pod, observed) {
            true => vec![Step::Finish],
            false => vec![Step::CreateSandbox],
        };
    }

    let mut steps = Vec::new();
    let has_started = main
        .iter()
        .any(|container| observed.latest_active(container).is_some());
    for container in init {
        let status = observed
            .latest_active(container)
            .map(|latest| &latest.status);
        match status {
            Some(status) if is_running(status) => {
                // The next container can depend on this one.
                let has_started = has_started || health_of(pod, container, status, health).started;
                if !is_sidecar(container) || !has_started {
                    return steps;
                }
            }
            Some(status)
                if !is_sidecar(container)
                    && status.state() == ContainerState::ContainerExited
                    && status.exit_code == 0 => {}
            // Finished init containers can have been removed.
            _ if has_started && !is_sidecar(container) => {}
            Some(status) if is_final(pod, container, status) => return vec![Step::Finish],
            _ => {
                steps.push(Step::Start(container));
                if !has_started {
                    return steps;
                }
            }
        }
    }
    for container in main {
        let latest = observed.latest(container);
        let is_settled = latest.is_some_and(|latest| {
            let is_active = observed
                .active()
                .is_some_and(|active| active.id == latest.sandbox);
            is_final(pod, container, &latest.status) || (is_active && is_running(&latest.status))
        });
        if !is_settled {
            steps.push(Step::Start(container));
        }
    }
    steps
}

/// What is known about the health of a running container.
pub(super) fn health_of(
    pod: &Value,
    container: &Value,
    status: &ContainerStatus,
    health: &HealthMap,
) -> Health {
    if let Some(health) = health.get(&status.id) {
        return *health;
    }
    let id = container_id(status);
    let reported = ["containerStatuses", "initContainerStatuses"]
        .into_iter()
        .flat_map(|list| items(at(pod, &["status", list])))
        .find(|old| old["containerID"] == id.as_str() && !old["state"]["running"].is_null());
    Health::initial(container, reported)
}

fn container_id(status: &ContainerStatus) -> String {
    format!("containerd://{}", status.id)
}

/// Whether an init container failed for good, which ends the Pod.
fn has_failed_init(pod: &Value, observed: &Observed) -> bool {
    items(at(pod, &["spec", "initContainers"]))
        .iter()
        .any(|container| {
            observed.latest(container).is_some_and(|latest| {
                is_final(pod, container, &latest.status) && latest.status.exit_code != 0
            })
        })
}

/// Information for the status that does not come from the runtime.
pub(super) struct Facts<'a> {
    pub(super) host_address: &'a str,
    pub(super) pod_address: &'a str,
    /// Why containers do not run: a reason and a message by container name.
    pub(super) waiting: &'a HashMap<String, (String, String)>,
    /// What containers wrote before they ended, by container ID.
    pub(super) messages: &'a HashMap<String, String>,
    pub(super) health: &'a HealthMap,
    /// Why a resize waits for room on the node.
    pub(super) pending: Option<&'a (&'static str, String)>,
    /// Why the runtime could not change the resources of a container.
    pub(super) resize_error: Option<&'a str>,
    /// What the worker gave running containers, by container ID.
    pub(super) applied: &'a HashMap<String, resize::Applied>,
}

/// Build the status of a Pod.
pub(super) fn status(pod: &Value, observed: &Observed, facts: &Facts) -> Value {
    let main = items(at(pod, &["spec", "containers"]));
    let init = items(at(pod, &["spec", "initContainers"]));
    let previous = at(pod, &["status"]);
    let list = |containers: &[Value], key: &str| -> Vec<Value> {
        containers
            .iter()
            .map(|container| {
                let old = items(&previous[key]).iter();
                let old = old
                    .clone()
                    .find(|status| status["name"] == container["name"]);
                let mut status = container_status(
                    pod,
                    container,
                    observed,
                    old,
                    facts,
                    key == "initContainerStatuses",
                );
                if key != "ephemeralContainerStatuses" {
                    add_resources(pod, container, observed, old, facts, &mut status);
                }
                status
            })
            .collect()
    };
    let main_statuses = list(main, "containerStatuses");
    let init_statuses = list(init, "initContainerStatuses");

    let phase = phase(pod, observed);
    let is_ended = ["Succeeded", "Failed"].contains(&phase);
    let has_started = main
        .iter()
        .any(|container| observed.latest(container).is_some());
    let is_complete = |(container, status): &(&Value, &Value)| {
        if is_sidecar(container) {
            status["started"] == true
        } else {
            at(status, &["state", "terminated", "exitCode"]) == 0
        }
    };
    let init_pairs = || init.iter().zip(&init_statuses);
    let is_initialized = has_started || init_pairs().all(|pair| is_complete(&pair));
    let incomplete = names(init_pairs().filter(|pair| !is_complete(pair)));
    let sidecars = init_pairs().filter(|(container, _)| is_sidecar(container));
    let unready = names(
        sidecars
            .chain(main.iter().zip(&main_statuses))
            .filter(|(_, status)| status["ready"] != true),
    );
    let is_ready = !is_ended
        && main_statuses.iter().all(|status| status["ready"] == true)
        && init
            .iter()
            .zip(&init_statuses)
            .all(|(container, status)| !is_sidecar(container) || status["ready"] == true);
    let has_sandbox = observed.active().is_some();
    let reason = match phase {
        "Succeeded" => "PodCompleted",
        "Failed" => "PodFailed",
        _ => "ContainersNotReady",
    };
    // Other programs can have a say in this by setting conditions.
    let gates_are_open = items(at(pod, &["spec", "readinessGates"]))
        .iter()
        .all(|gate| {
            let mut conditions = items(&previous["conditions"]).iter();
            conditions.any(|condition| {
                condition["type"] == gate["conditionType"] && condition["status"] == "True"
            })
        });
    let gate_reason = if is_ready {
        "ReadinessGatesNotReady"
    } else {
        reason
    };
    let incomplete = format!("containers with incomplete status: [{incomplete}]");
    let unready = format!("containers with unready status: [{unready}]");
    // Nothing is wrong with the containers of a Pod that ended.
    let unready = if is_ended { "" } else { unready.as_str() };
    let gate_message = if is_ready {
        "the status of pod readiness gate is not \"True\""
    } else {
        unready
    };
    let conditions: Vec<_> = [
        // The scheduler said the same, but maybe about an earlier generation.
        ("PodScheduled", true, "", ""),
        ("PodReadyToStartContainers", has_sandbox, "", ""),
        (
            "Initialized",
            is_initialized,
            "ContainersNotInitialized",
            &incomplete,
        ),
        ("ContainersReady", is_ready, reason, unready),
        (
            "Ready",
            is_ready && gates_are_open,
            gate_reason,
            gate_message,
        ),
    ]
    .into_iter()
    .map(|(kind, is_true, reason, message)| {
        condition(pod, kind, is_true.then_some(()).ok_or((reason, message)))
    })
    .chain(resize_conditions(pod, observed, facts))
    .collect();

    // Otherwise, a patch keeps the addresses from before.
    let replace = json!({"$patch": "replace"});
    let mut status = json!({
        "phase": phase,
        "observedGeneration": pod["metadata"]["generation"],
        "conditions": conditions,
        "hostIP": facts.host_address,
        "hostIPs": [replace, {"ip": facts.host_address}],
        "startTime": match previous["startTime"].as_str() {
            Some(time) => json!(time),
            None => json!(now_timestamp()),
        },
        "containerStatuses": main_statuses,
    });
    if !init.is_empty() {
        status["initContainerStatuses"] = init_statuses.into();
    }
    let debugging = items(at(pod, &["spec", "ephemeralContainers"]));
    if !debugging.is_empty() {
        let mut statuses = list(debugging, "ephemeralContainerStatuses");
        for status in &mut statuses {
            // Nobody waits for them.
            status["ready"] = false.into();
        }
        status["ephemeralContainerStatuses"] = statuses.into();
    }
    if !facts.pod_address.is_empty() {
        status["podIP"] = facts.pod_address.into();
        status["podIPs"] = json!([replace, {"ip": facts.pod_address}]);
    }
    status
}

/// The resources of a container: what the node granted, and what it runs with.
fn add_resources(
    pod: &Value,
    container: &Value,
    observed: &Observed,
    old: Option<&Value>,
    facts: &Facts,
    status: &mut Value,
) {
    let requests = at(container, &["resources", "requests"]);
    if requests.as_object().is_some_and(|list| !list.is_empty()) {
        status["allocatedResources"] = requests.clone();
    }
    let latest = observed.latest(container).map(|latest| &latest.status);
    let is_behind = latest.is_some_and(|latest| {
        is_running(latest)
            && !resize::is_applied(pod, container, latest, facts.applied.get(&latest.id))
    });
    let before = old
        .map(|old| &old["resources"])
        .filter(|old| old.is_object());
    status["resources"] = match before {
        // Until the runtime applies a resize, the container has what it had.
        Some(before) if is_behind => before.clone(),
        _ => resize::shown(container),
    };
}

/// Conditions about a resize that waits, or that the runtime has not applied yet. Absent ones
/// are removed from the status.
fn resize_conditions(pod: &Value, observed: &Observed, facts: &Facts) -> Vec<Value> {
    let is_behind = resize::all_containers(pod).any(|container| {
        observed.latest(container).is_some_and(|latest| {
            is_running(&latest.status)
                && !resize::is_applied(
                    pod,
                    container,
                    &latest.status,
                    facts.applied.get(&latest.status.id),
                )
        })
    });
    let in_progress = match facts.resize_error {
        Some(message) => Some(("Error", message)),
        None => is_behind.then_some(("", "")),
    };
    let pending = facts
        .pending
        .map(|(reason, message)| (*reason, message.as_str()));
    [
        ("PodResizePending", pending),
        ("PodResizeInProgress", in_progress),
    ]
    .into_iter()
    .map(|(kind, state)| match state {
        None => json!({"type": kind, "$patch": "delete"}),
        Some((reason, message)) => {
            let mut condition = condition(pod, kind, Ok(()));
            condition["reason"] = (!reason.is_empty()).then_some(reason).into();
            condition["message"] = (!message.is_empty()).then_some(message).into();
            // Like the transition, the time stays while nothing changes.
            let previous = items(at(pod, &["status", "conditions"]))
                .iter()
                .find(|old| old["type"] == kind && old["reason"] == condition["reason"])
                .map(|old| old["lastProbeTime"].clone())
                .filter(Value::is_string);
            condition["lastProbeTime"] = previous.unwrap_or_else(|| now_timestamp().into());
            condition
        }
    })
    .collect()
}

/// The names of containers, as they appear in messages.
fn names<'a>(containers: impl Iterator<Item = (&'a Value, &'a Value)>) -> String {
    let names: Vec<_> = containers
        .map(|(container, _)| text(container, &["name"]))
        .collect();
    names.join(" ")
}

/// Describe an aspect of a Pod. The error consists of the reason and a message.
fn condition(pod: &Value, kind: &str, state: Result<(), (&str, &str)>) -> Value {
    let status = if state.is_ok() { "True" } else { "False" };
    let (reason, message) = state.err().unwrap_or_default();
    // Null removes the text of an earlier state.
    let optional = |text: &str| (!text.is_empty()).then(|| text.to_owned());
    let since = items(at(pod, &["status", "conditions"]))
        .iter()
        .find(|condition| condition["type"] == kind && condition["status"] == status)
        .map_or_else(
            || json!(now_timestamp()),
            |condition| condition["lastTransitionTime"].clone(),
        );
    json!({
        "type": kind,
        "status": status,
        "observedGeneration": pod["metadata"]["generation"],
        "reason": optional(reason),
        "message": optional(message),
        "lastTransitionTime": since,
    })
}

fn phase(pod: &Value, observed: &Observed) -> &'static str {
    let main = items(at(pod, &["spec", "containers"]));
    let latest: Vec<_> = main
        .iter()
        .filter_map(|container| Some((container, &observed.latest(container)?.status)))
        .collect();
    if latest.is_empty() && has_failed_init(pod, observed) {
        return "Failed";
    }
    if latest.len() < main.len() {
        return "Pending";
    }
    if latest
        .iter()
        .all(|(container, status)| is_final(pod, container, status))
    {
        let is_successful = latest.iter().all(|(_, status)| status.exit_code == 0);
        return if is_successful { "Succeeded" } else { "Failed" };
    }
    // Pods whose containers never started are still pending.
    let has_run = latest.iter().any(|(_, status)| status.started_at > 0);
    if has_run { "Running" } else { "Pending" }
}

fn container_status(
    pod: &Value,
    container: &Value,
    observed: &Observed,
    old: Option<&Value>,
    facts: &Facts,
    is_init: bool,
) -> Value {
    let name = text(container, &["name"]);
    let waiting = facts.waiting.get(name);
    let describe = |(reason, message): &(String, String)| json!({"waiting": {"reason": reason, "message": message}});
    // Like upstream, regardless of whether the init containers have ended.
    let default_reason = if items(at(pod, &["spec", "initContainers"])).is_empty() {
        "ContainerCreating"
    } else {
        "PodInitializing"
    };
    let Some(latest) = observed.latest(container) else {
        // After a restart of the host, the old state is only known from the previous status.
        let restarts = old.map_or(0, |old| old["restartCount"].as_i64().unwrap_or(0));
        return json!({
            "name": name,
            "image": container["image"],
            "imageID": "",
            "ready": false,
            "started": false,
            "restartCount": restarts,
            "state": waiting.map_or_else(|| json!({"waiting": {"reason": default_reason}}), describe),
        });
    };
    let status = &latest.status;
    let health = health_of(pod, container, status, facts.health);
    let is_running = is_running(status);
    let exited = |container: &Container| terminated(&container.status, facts);
    // While a container waits for its restart, its end becomes the last state.
    let (state, last) = match status.state() {
        ContainerState::ContainerRunning => (
            json!({"running": {"startedAt": format_time(status.started_at)}}),
            None,
        ),
        ContainerState::ContainerExited => match waiting {
            Some(waiting) => (describe(waiting), Some(exited(latest))),
            None => (exited(latest), None),
        },
        _ => {
            let default = || json!({"waiting": {"reason": default_reason}});
            (waiting.map_or_else(default, describe), None)
        }
    };
    let before = observed.containers.iter().find(|other| {
        other.status.id != status.id
            && other
                .status
                .metadata
                .as_ref()
                .map(|metadata| &metadata.name)
                == status.metadata.as_ref().map(|metadata| &metadata.name)
            && other.status.state() == ContainerState::ContainerExited
    });
    let is_completed = is_init
        && !is_sidecar(container)
        && status.exit_code == 0
        && status.state() == ContainerState::ContainerExited;
    json!({
        "name": name,
        "image": container["image"],
        "imageID": status.image_ref,
        "containerID": container_id(status),
        "ready": is_running && health.ready && (!is_init || is_sidecar(container)) || is_completed,
        "started": is_running && health.started,
        "restartCount": attempt(status),
        "state": state,
        "lastState": last.or_else(|| before.map(exited)).unwrap_or_else(|| json!({})),
    })
}

pub(super) fn attempt(status: &ContainerStatus) -> u32 {
    status
        .metadata
        .as_ref()
        .map_or(0, |metadata| metadata.attempt)
}

fn terminated(status: &ContainerStatus, facts: &Facts) -> Value {
    let reason = match (status.reason.as_str(), status.exit_code) {
        ("", 0) => "Completed",
        ("", _) => "Error",
        (reason, _) => reason,
    };
    let message = facts.messages.get(&status.id).unwrap_or(&status.message);
    let mut end = json!({
        "exitCode": status.exit_code,
        "reason": reason,
        "startedAt": format_time(status.started_at),
        "finishedAt": format_time(status.finished_at),
        "containerID": container_id(status),
    });
    if !message.is_empty() {
        end["message"] = message.as_str().into();
    }
    json!({"terminated": end})
}

pub(super) fn from_nanoseconds(time: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp_nanos(time.into()).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

fn format_time(nanoseconds: i64) -> Value {
    let time = from_nanoseconds(nanoseconds);
    let time = time.replace_nanosecond(0).unwrap_or(time);
    time.format(&Rfc3339).map_or(Value::Null, Value::from)
}

#[cfg(test)]
mod tests {
    use super::super::cri::v1::ContainerMetadata;
    use super::*;
    use crate::agent::cri::v1::ContainerResources;

    const SECOND: i64 = 1_000_000_000;

    fn pod(policy: &str, init: &[Value], main: &[&str]) -> Value {
        let main: Vec<_> = main
            .iter()
            .map(|name| json!({"name": name, "image": "a:1"}))
            .collect();
        json!({
            "metadata": {"name": "web", "generation": 1},
            "spec": {"restartPolicy": policy, "initContainers": init, "containers": main},
        })
    }

    fn sandbox(id: &str, is_ready: bool) -> PodSandbox {
        let state = if is_ready {
            PodSandboxState::SandboxReady
        } else {
            PodSandboxState::SandboxNotready
        };
        PodSandbox {
            id: id.to_owned(),
            state: state.into(),
            ..Default::default()
        }
    }

    /// A container in sandbox `1`. The exit code is missing while it runs.
    fn container(name: &str, attempt: u32, exit_code: Option<i32>) -> Container {
        let state = match exit_code {
            Some(_) => ContainerState::ContainerExited,
            None => ContainerState::ContainerRunning,
        };
        Container {
            sandbox: "1".to_owned(),
            status: ContainerStatus {
                id: format!("{name}-{attempt}"),
                metadata: Some(ContainerMetadata {
                    name: name.to_owned(),
                    attempt,
                }),
                state: state.into(),
                started_at: SECOND,
                finished_at: if exit_code.is_some() { 2 * SECOND } else { 0 },
                exit_code: exit_code.unwrap_or(0),
                ..Default::default()
            },
        }
    }

    fn observed(containers: &[Container]) -> Observed {
        Observed {
            sandboxes: vec![sandbox("1", true)],
            containers: containers.to_vec(),
        }
    }

    fn steps(pod: &Value, observed: &Observed) -> Vec<String> {
        next_steps(pod, observed, &HashMap::new())
            .iter()
            .map(|step| match step {
                Step::CreateSandbox => "sandbox".to_owned(),
                Step::Start(container) => text(container, &["name"]).to_owned(),
                Step::Finish => "finish".to_owned(),
            })
            .collect()
    }

    fn describe(pod: &Value, observed: &Observed, waiting: &[(&str, &str)]) -> Value {
        let waiting = waiting
            .iter()
            .map(|(name, reason)| ((*name).to_owned(), ((*reason).to_owned(), String::new())))
            .collect();
        let facts = Facts {
            host_address: "192.168.1.5",
            pod_address: "10.42.0.7",
            waiting: &waiting,
            messages: &HashMap::new(),
            health: &HashMap::new(),
            pending: None,
            resize_error: None,
            applied: &HashMap::new(),
        };
        status(pod, observed, &facts)
    }

    #[test]
    fn statuses_show_resizes_until_the_runtime_applies_them() {
        let mut pod = pod("Always", &[], &["a"]);
        pod["spec"]["containers"][0]["resources"] = json!({"requests": {"cpu": "100m"}});
        let mut running = container("a", 0, None);
        let applied = super::super::spec::resources(&pod, &pod["spec"]["containers"][0]);
        running.status.resources = Some(ContainerResources {
            linux: Some(applied),
            ..Default::default()
        });
        let status = describe(&pod, &observed(&[running.clone()]), &[]);
        let main = &status["containerStatuses"][0];
        assert_eq!(main["allocatedResources"], json!({"cpu": "100m"}));
        assert_eq!(main["resources"], json!({"requests": {"cpu": "100m"}}));
        let types = |status: &Value| -> Vec<Value> {
            let conditions = status["conditions"].as_array().cloned().unwrap_or_default();
            let resize = conditions.into_iter().filter(|condition| {
                condition["type"]
                    .as_str()
                    .is_some_and(|kind| kind.starts_with("PodResize"))
            });
            resize
                .map(|condition| condition["$patch"].clone())
                .collect()
        };
        assert_eq!(types(&status), [json!("delete"), json!("delete")]);

        // Granted, but not applied yet.
        pod["status"] = status;
        pod["spec"]["containers"][0]["resources"] = json!({"requests": {"cpu": "200m"}});
        let status = describe(&pod, &observed(&[running]), &[]);
        let main = &status["containerStatuses"][0];
        assert_eq!(main["allocatedResources"], json!({"cpu": "200m"}));
        assert_eq!(main["resources"], json!({"requests": {"cpu": "100m"}}));
        assert_eq!(types(&status), [json!("delete"), Value::Null]);
    }

    #[test]
    fn restarts_follow_the_policy() {
        for (policy, exit_code, expected) in [
            ("Always", 0, "a"),
            ("Always", 1, "a"),
            ("OnFailure", 0, "finish"),
            ("OnFailure", 1, "a"),
            ("Never", 0, "finish"),
            ("Never", 1, "finish"),
        ] {
            let pod = pod(policy, &[], &["a"]);
            let observed = observed(&[container("a", 0, Some(exit_code))]);
            assert_eq!(steps(&pod, &observed), [expected], "{policy} {exit_code}");
        }
        let pod = pod("Never", &[], &["a", "b"]);
        assert_eq!(steps(&pod, &Observed::default()), ["sandbox"]);
        assert_eq!(steps(&pod, &observed(&[])), ["a", "b"]);
        let partly = observed(&[container("a", 0, Some(1)), container("b", 0, None)]);
        assert_eq!(steps(&pod, &partly), [""; 0]);
    }

    #[test]
    fn init_containers_run_one_after_the_other() {
        let init = [
            json!({"name": "first"}),
            json!({"name": "sidecar", "restartPolicy": "Always"}),
            json!({"name": "second"}),
        ];
        let pod = pod("OnFailure", &init, &["a"]);
        let (first, sidecar, second) = (
            container("first", 0, Some(0)),
            container("sidecar", 0, None),
            container("second", 0, None),
        );
        assert_eq!(steps(&pod, &observed(&[])), ["first"]);
        assert_eq!(
            steps(&pod, &observed(&[container("first", 0, None)])),
            [""; 0]
        );
        assert_eq!(
            steps(&pod, &observed(&[container("first", 0, Some(1))])),
            ["first"]
        );
        assert_eq!(
            steps(&pod, &observed(std::slice::from_ref(&first))),
            ["sidecar"]
        );
        assert_eq!(
            steps(&pod, &observed(&[first.clone(), sidecar.clone()])),
            ["second"]
        );
        let running = observed(&[first.clone(), sidecar.clone(), second]);
        assert_eq!(steps(&pod, &running), [""; 0]);
        let second = container("second", 0, Some(0));
        let done = observed(&[first.clone(), sidecar, second.clone()]);
        assert_eq!(steps(&pod, &done), ["a"]);
        assert_eq!(describe(&pod, &done, &[])["phase"], "Pending");

        // A sidecar restarts at any time. Other init containers do not.
        let stopped = container("sidecar", 0, Some(0));
        let main = container("a", 0, None);
        assert_eq!(steps(&pod, &observed(&[stopped, main])), ["sidecar"]);
    }

    #[test]
    fn unproven_containers_are_not_ready() {
        let init = [json!({
            "name": "sidecar", "restartPolicy": "Always", "startupProbe": {},
        })];
        let mut pod = pod("Always", &init, &["a"]);
        let sidecar = observed(&[container("sidecar", 0, None)]);
        // The main container waits until the sidecar has started.
        assert_eq!(steps(&pod, &sidecar), [""; 0]);
        let started = Health {
            started: true,
            ready: true,
        };
        let health = HashMap::from([("sidecar-0".to_owned(), started)]);
        assert_eq!(next_steps(&pod, &sidecar, &health).len(), 1);

        pod["spec"]["initContainers"] = json!([]);
        pod["spec"]["containers"][0]["readinessProbe"] = json!({});
        let running = observed(&[container("a", 0, None)]);
        let status = describe(&pod, &running, &[]);
        let main = &status["containerStatuses"][0];
        assert_eq!(
            (&main["started"], &main["ready"]),
            (&json!(true), &json!(false))
        );
        // The reported state survives a restart of the server, but only for the same container.
        pod["status"] = status;
        pod["status"]["containerStatuses"][0]["ready"] = true.into();
        let is_ready = |containers: &[Container]| {
            describe(&pod, &observed(containers), &[])["containerStatuses"][0]["ready"].clone()
        };
        assert_eq!(is_ready(&[container("a", 0, None)]), true);
        assert_eq!(is_ready(&[container("a", 1, None)]), false);
    }

    #[test]
    fn a_failed_init_container_ends_the_pod() {
        let pod = pod("Never", &[json!({"name": "first"})], &["a"]);
        let failed = observed(&[container("first", 0, Some(1))]);
        assert_eq!(steps(&pod, &failed), ["finish"]);
        assert_eq!(describe(&pod, &failed, &[])["phase"], "Failed");
        let stopped = Observed {
            sandboxes: vec![sandbox("1", false)],
            ..failed
        };
        assert_eq!(steps(&pod, &stopped), ["finish"]);
    }

    #[test]
    fn a_lost_sandbox_is_replaced() {
        let init = [json!({"name": "first"})];
        let pod = pod("Always", &init, &["a"]);
        let containers = [container("first", 0, Some(0)), container("a", 3, Some(255))];
        let mut observed = observed(&containers);
        observed.sandboxes = vec![sandbox("1", false)];
        assert_eq!(steps(&pod, &observed), ["sandbox"]);
        observed.sandboxes.insert(0, sandbox("2", true));
        assert_eq!(steps(&pod, &observed), ["first"]);
        let mut again = container("first", 1, Some(0));
        again.sandbox = "2".to_owned();
        observed.containers.insert(0, again);
        assert_eq!(steps(&pod, &observed), ["a"]);
    }

    #[test]
    fn finished_pods_do_not_start_again() {
        let pod = pod("Never", &[], &["a"]);
        let mut observed = observed(&[container("a", 0, Some(0))]);
        observed.sandboxes = vec![sandbox("1", false)];
        assert_eq!(steps(&pod, &observed), ["finish"]);
        let status = describe(&pod, &observed, &[]);
        assert_eq!(status["phase"], "Succeeded");
        assert_eq!(status["containerStatuses"][0]["ready"], false);
    }

    #[test]
    fn the_status_describes_running_and_crashing_containers() {
        let pod = pod("Always", &[], &["a", "b"]);
        let status = describe(
            &pod,
            &observed(&[container("a", 0, None)]),
            &[("b", "ErrImagePull")],
        );
        assert_eq!(status["phase"], "Pending");
        let reason = &status["containerStatuses"][1]["state"]["waiting"]["reason"];
        assert_eq!(reason, "ErrImagePull");

        let both = [container("a", 0, None), container("b", 0, None)];
        let status = describe(&pod, &observed(&both), &[]);
        assert_eq!(status["phase"], "Running");
        let ready = |status: &Value| {
            let conditions = status["conditions"].as_array().expect("conditions");
            let ready = conditions
                .iter()
                .find(|condition| condition["type"] == "Ready");
            ready.expect("condition")["status"].clone()
        };
        assert_eq!(ready(&status), "True");
        for field in ["hostIPs", "podIPs"] {
            assert_eq!(status[field][0], json!({"$patch": "replace"}));
            assert_eq!(items(&status[field]).len(), 2);
        }

        let crashed = [
            container("a", 0, None),
            container("b", 2, Some(7)),
            container("b", 1, Some(6)),
        ];
        let status = describe(&pod, &observed(&crashed), &[("b", "CrashLoopBackOff")]);
        let b = &status["containerStatuses"][1];
        assert_eq!(
            (&status["phase"], ready(&status)),
            (&json!("Running"), json!("False"))
        );
        assert_eq!(b["restartCount"], 2);
        assert_eq!(b["state"]["waiting"]["reason"], "CrashLoopBackOff");
        assert_eq!(b["lastState"]["terminated"]["exitCode"], 7);
        assert_eq!(
            b["lastState"]["terminated"]["finishedAt"],
            "1970-01-01T00:00:02Z"
        );
    }

    #[test]
    fn waiting_containers_tell_about_init_containers() {
        let reasons = |init: &[Value]| {
            let status = describe(&pod("Always", init, &["main"]), &observed(&[]), &[]);
            status["containerStatuses"][0]["state"]["waiting"]["reason"].clone()
        };
        assert_eq!(reasons(&[]), "ContainerCreating");
        assert_eq!(reasons(&[json!({"name": "first"})]), "PodInitializing");
    }

    #[test]
    fn delays_grow_until_a_container_is_healthy() {
        let mut backoff = Backoff::default();
        let mut exit = |seconds: i64| {
            let mut status = container("a", 0, Some(1)).status;
            status.finished_at = status.started_at + seconds * SECOND;
            backoff.exit(&status);
            let finished = from_nanoseconds(status.finished_at);
            let next = backoff.waits_until(finished);
            next.map_or(0, |next| (next - finished).whole_seconds())
        };
        let delays: Vec<_> = (0..8).map(|_| exit(1)).collect();
        assert_eq!(delays, [0, 10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(exit(600), 0);
        assert_eq!(exit(1), 10);

        let mut status = container("a", 0, Some(128)).status;
        status.started_at = 0;
        let mut backoff = Backoff::default();
        backoff.exit(&status);
        assert!(backoff.not_before.is_none());
        backoff.exit(&status);
        assert!(backoff.not_before.is_some());
    }

    #[test]
    fn containers_for_debugging_run_once() {
        let mut pod = pod("Always", &[], &["main"]);
        pod["spec"]["ephemeralContainers"] = json!([{"name": "debug", "image": "a:1"}]);
        let start = [Step::Start(&pod["spec"]["ephemeralContainers"][0])];
        let steps = |containers: Vec<Container>| {
            let observed = observed(&containers);
            next_steps(&pod, &observed, &HashMap::new())
        };
        let main = || container("main", 0, None);
        assert_eq!(steps(vec![main()]), start);
        assert_eq!(steps(vec![main(), container("debug", 0, None)]), []);
        assert_eq!(steps(vec![main(), container("debug", 0, Some(1))]), []);
        let containers = vec![main(), container("debug", 0, Some(1))];
        let status = describe(&pod, &observed(&containers), &[]);
        assert_eq!(status["phase"], "Running");
        assert_eq!(status["containerStatuses"][0]["ready"], true);
        let debug = &status["ephemeralContainerStatuses"][0];
        assert_eq!(debug["state"]["terminated"]["exitCode"], 1);

        // Its container can be gone after a restart.
        let mut later = pod.clone();
        later["status"] = status;
        let observed = observed(&[main()]);
        assert_eq!(next_steps(&later, &observed, &HashMap::new()), []);
    }
}
