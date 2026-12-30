//! Changes of the resources of containers while they run. The node grants the resources that a
//! Pod asks for, and the worker applies what was granted. Nothing here talks to the runtime.

use std::fs;
use std::io;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::cri::v1::{ContainerStatus, LinuxContainerResources};
use super::spec;
use crate::api::document::{at, items, text};
use crate::api::{quantity, totals};

/// What the node granted to the containers of a Pod, by container name.
pub(super) type Allocation = Map<String, Value>;

const FILE: &str = "allocated.json";
/// The resources that a resize can change.
const RESIZABLE: [&str; 2] = ["cpu", "memory"];

/// Why a resize waits: the reason and a message.
pub(super) type Pending = (&'static str, String);

pub(super) fn all_containers(pod: &Value) -> impl Iterator<Item = &Value> {
    ["initContainers", "containers"]
        .into_iter()
        .flat_map(|list| items(at(pod, &["spec", list])))
}

/// The resources that the containers of a Pod ask for.
pub(super) fn wanted(pod: &Value) -> Allocation {
    all_containers(pod)
        .map(|container| (text(container, &["name"]).to_owned(), shown(container)))
        .collect()
}

/// The last allocation, if the Pod already had one.
pub(super) fn load(directory: &Path) -> Option<Allocation> {
    let content = fs::read(directory.join(FILE)).ok()?;
    let granted: Allocation = serde_json::from_slice(&content).ok()?;
    // Older files had the resources as they were, with claims or null.
    Some(
        granted
            .into_iter()
            .map(|(name, resources)| (name, shown(&json!({"resources": resources}))))
            .collect(),
    )
}

/// What the status says was granted, for a Pod whose file is gone. While a container has not
/// applied a resize yet, this shows the amounts before it, so the resize is checked again.
fn from_status(pod: &Value) -> Option<Allocation> {
    let statuses = ["initContainerStatuses", "containerStatuses"]
        .into_iter()
        .flat_map(|list| items(at(pod, &["status", list])));
    let granted: Allocation = statuses
        .filter(|status| status["resources"].is_object())
        .map(|status| {
            (
                text(status, &["name"]).to_owned(),
                status["resources"].clone(),
            )
        })
        .collect();
    let is_complete =
        all_containers(pod).all(|container| granted.contains_key(text(container, &["name"])));
    (is_complete && !granted.is_empty()).then_some(granted)
}

fn save(directory: &Path, allocation: &Allocation) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    let path = directory.join(FILE);
    let temporary = path.with_extension("tmp");
    let content = serde_json::to_vec(allocation).map_err(io::Error::other)?;
    fs::write(&temporary, content)?;
    fs::File::open(&temporary)?.sync_all()?;
    fs::rename(temporary, path)
}

/// The Pod as the node runs it: with the requests and limits that were granted.
pub(super) fn view(pod: &Value, allocation: &Allocation) -> Value {
    let mut view = pod.clone();
    for list in ["initContainers", "containers"] {
        let Some(containers) = view["spec"][list].as_array_mut() else {
            continue;
        };
        for container in containers {
            let Some(granted) = allocation.get(text(container, &["name"])) else {
                continue;
            };
            let Some(fields) = container.as_object_mut() else {
                continue;
            };
            let mut resources = fields.remove("resources").unwrap_or_else(|| json!({}));
            if let Some(resources) = resources.as_object_mut() {
                for kind in ["requests", "limits"] {
                    match granted.get(kind) {
                        Some(list) => resources.insert(kind.to_owned(), list.clone()),
                        None => resources.remove(kind),
                    };
                }
            }
            fields.insert("resources".to_owned(), resources);
        }
    }
    view
}

/// Grant what the Pod asks for if the node has room for it. A new Pod gets what it asks for,
/// because the scheduler already decided that. `others` are the other Pods on the node, with
/// what was granted to them.
pub(super) fn allocate(
    directory: &Path,
    pod: &Value,
    capacity: &Value,
    others: &[Value],
) -> io::Result<(Allocation, Option<Pending>)> {
    let wanted = wanted(pod);
    let current = load(directory).or_else(|| from_status(pod));
    let Some(current) = current else {
        save(directory, &wanted)?;
        return Ok((wanted, None));
    };
    if current == wanted {
        if load(directory).is_none() {
            save(directory, &current)?;
        }
        return Ok((current, None));
    }
    if let Some(pending) = check_room(&view(pod, &wanted), capacity, others) {
        if load(directory).is_none() {
            save(directory, &current)?;
        }
        return Ok((current, Some(pending)));
    }
    save(directory, &wanted)?;
    Ok((wanted, None))
}

/// Why the node cannot grant the requests of a Pod.
fn check_room(pod: &Value, capacity: &Value, others: &[Value]) -> Option<Pending> {
    let requested = totals(pod, "requests");
    for resource in RESIZABLE {
        let amount = requested.get(resource).copied().unwrap_or(0.0);
        let total = capacity.get(resource).and_then(quantity).unwrap_or(0.0);
        let shown = |amount: f64| show(resource, amount);
        if amount > total {
            let message = format!(
                "Node didn't have enough capacity: {resource}, requested: {}, capacity: {}",
                shown(amount),
                shown(total)
            );
            return Some(("Infeasible", message));
        }
        let used: f64 = others
            .iter()
            .map(|other| {
                totals(other, "requests")
                    .get(resource)
                    .copied()
                    .unwrap_or(0.0)
            })
            .sum();
        if amount + used > total * (1.0 + 1e-9) {
            let message = format!(
                "Node didn't have enough resource: {resource}, requested: {}, used: {}, \
                 capacity: {}",
                shown(amount),
                shown(used),
                shown(total)
            );
            return Some(("Deferred", message));
        }
    }
    None
}

/// Amounts as upstream shows them: millicores and bytes.
#[expect(clippy::cast_possible_truncation, reason = "the amounts are limited")]
fn show(resource: &str, amount: f64) -> i64 {
    if resource == "cpu" {
        (amount * 1000.0).round() as i64
    } else {
        amount.round() as i64
    }
}

/// The policy of a container for changes of a resource.
fn restarts_for(container: &Value, resource: &str) -> bool {
    items(&container["resizePolicy"]).iter().any(|policy| {
        policy["resourceName"] == resource && policy["restartPolicy"] == "RestartContainer"
    })
}

/// What the worker gave a container.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Applied {
    pub(super) resources: LinuxContainerResources,
    /// The runtime knows nothing of it, but a policy can need a restart for it.
    pub(super) memory_request: Option<f64>,
}

/// What a container gets from the view of its Pod.
pub(super) fn applied(pod: &Value, container: &Value) -> Applied {
    Applied {
        resources: spec::resources(pod, container),
        memory_request: memory_request(container),
    }
}

fn memory_request(container: &Value) -> Option<f64> {
    quantity(at(container, &["resources", "requests", "memory"]))
}

/// What a running container needs to get the resources that were granted to it.
#[derive(Debug, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "one value at a time, for a short while"
)]
pub(super) enum Change {
    /// It has them.
    None,
    /// The runtime changes them while it runs. `record` is what the container has afterwards.
    Update {
        send: LinuxContainerResources,
        record: Applied,
        /// Whether the memory limit becomes smaller, or appears.
        is_lower: bool,
    },
    /// It has to start again.
    Restart,
}

/// Compare the resources of a running container with what was granted. `pod` is the view.
/// `applied` is what the worker gave it, which is preferred to what the runtime reports.
pub(super) fn change(
    pod: &Value,
    container: &Value,
    status: &ContainerStatus,
    applied: Option<&Applied>,
) -> Change {
    let recorded = applied.map(|applied| &applied.resources);
    let Some(present) = recorded.or_else(|| actual(status)) else {
        // Without information, nothing can be compared.
        return Change::None;
    };
    let wanted = spec::resources(pod, container);
    let cpu = (wanted.cpu_quota, wanted.cpu_period, wanted.cpu_shares)
        != (present.cpu_quota, present.cpu_period, present.cpu_shares);
    // Only the own record knows the memory request.
    let memory = wanted.memory_limit_in_bytes != present.memory_limit_in_bytes
        || applied.is_some_and(|applied| applied.memory_request != memory_request(container));
    if !cpu && !memory {
        return Change::None;
    }
    if (cpu && restarts_for(container, "cpu")) || (memory && restarts_for(container, "memory")) {
        return Change::Restart;
    }
    let limit = wanted.memory_limit_in_bytes;
    let old = present.memory_limit_in_bytes;
    let is_lower = limit > 0 && (old == 0 || limit < old);
    // As upstream, a resize does not change how likely the kernel ends a running container.
    let mut send = wanted.clone();
    send.oom_score_adj =
        actual(status).map_or(present.oom_score_adj, |actual| actual.oom_score_adj);
    Change::Update {
        send,
        record: Applied {
            resources: wanted,
            memory_request: memory_request(container),
        },
        is_lower,
    }
}

fn actual(status: &ContainerStatus) -> Option<&LinuxContainerResources> {
    status.resources.as_ref()?.linux.as_ref()
}

/// Whether a container runs with the resources that were granted to it.
pub(super) fn is_applied(
    pod: &Value,
    container: &Value,
    status: &ContainerStatus,
    applied: Option<&Applied>,
) -> bool {
    change(pod, container, status, applied) == Change::None
}

/// The resources of a container for its status: the granted ones, without claims.
pub(super) fn shown(container: &Value) -> Value {
    let resources = at(container, &["resources"]);
    let mut shown = json!({});
    for kind in ["requests", "limits"] {
        if let Some(list) = resources[kind].as_object().filter(|list| !list.is_empty()) {
            shown[kind] = Value::Object(list.clone());
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::cri::v1::ContainerResources;

    fn pod(resources: Value) -> Value {
        json!({
            "metadata": {"name": "web", "uid": "1"},
            "spec": {"containers": [{"name": "main", "resources": resources}]},
            "status": {"qosClass": "Burstable"},
        })
    }

    fn running(pod: &Value) -> ContainerStatus {
        let container = &pod["spec"]["containers"][0];
        ContainerStatus {
            resources: Some(ContainerResources {
                linux: Some(spec::resources(pod, container)),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn new_pods_get_what_they_ask_for_and_resizes_wait_for_room() {
        let directory = tempfile::tempdir().expect("directory");
        let capacity = json!({"cpu": "2", "memory": "1Gi"});
        let small = pod(json!({"requests": {"cpu": "500m"}}));
        let (granted, pending) =
            allocate(directory.path(), &small, &capacity, &[]).expect("allocate");
        assert_eq!(granted["main"]["requests"]["cpu"], "500m");
        assert!(pending.is_none());

        let large = pod(json!({"requests": {"cpu": "3"}}));
        let (granted, pending) =
            allocate(directory.path(), &large, &capacity, &[]).expect("allocate");
        assert_eq!(granted["main"]["requests"]["cpu"], "500m");
        assert_eq!(pending.map(|(reason, _)| reason), Some("Infeasible"));

        let other = pod(json!({"requests": {"cpu": "1"}}));
        let larger = pod(json!({"requests": {"cpu": "1500m"}}));
        let others = [other];
        let (_, pending) =
            allocate(directory.path(), &larger, &capacity, &others).expect("allocate");
        let (reason, message) = pending.expect("pending");
        assert_eq!(reason, "Deferred");
        assert!(message.contains("requested: 1500, used: 1000, capacity: 2000"));
        let (granted, pending) = allocate(directory.path(), &larger, &capacity, &[]).expect("fits");
        assert_eq!(granted["main"]["requests"]["cpu"], "1500m");
        assert!(pending.is_none());
        assert_eq!(load(directory.path()), Some(granted));
    }

    #[test]
    fn containers_restart_only_if_their_policy_says_so() {
        let old = pod(json!({"requests": {"cpu": "100m"}, "limits": {"memory": "64Mi"}}));
        let status = running(&old);
        assert!(is_applied(
            &old,
            &old["spec"]["containers"][0],
            &status,
            None
        ));
        let mut new = pod(json!({"requests": {"cpu": "200m"}, "limits": {"memory": "64Mi"}}));
        let container = new["spec"]["containers"][0].clone();
        let Change::Update { send, is_lower, .. } = change(&new, &container, &status, None) else {
            panic!("an update");
        };
        assert_eq!(send.cpu_shares, 204);
        assert!(!is_lower);
        new["spec"]["containers"][0]["resizePolicy"] =
            json!([{"resourceName": "memory", "restartPolicy": "RestartContainer"}]);
        let container = new["spec"]["containers"][0].clone();
        assert!(matches!(
            change(&new, &container, &status, None),
            Change::Update { .. }
        ));
        let mut more = pod(json!({"requests": {"cpu": "100m"}, "limits": {"memory": "128Mi"}}));
        more["spec"]["containers"][0]["resizePolicy"] = container["resizePolicy"].clone();
        let container = more["spec"]["containers"][0].clone();
        assert_eq!(change(&more, &container, &status, None), Change::Restart);
    }

    #[test]
    fn the_own_record_counts_more_than_the_runtime() {
        let old = pod(json!({"requests": {"cpu": "100m", "memory": "64Mi"}}));
        let mut status = running(&old);
        let container = old["spec"]["containers"][0].clone();
        let applied = applied(&old, &container);
        // A runtime that reports something else does not cause updates again and again.
        if let Some(linux) = status.resources.as_mut().and_then(|r| r.linux.as_mut()) {
            linux.cpu_shares = 7;
            linux.oom_score_adj = 0;
        }
        assert!(is_applied(&old, &container, &status, Some(&applied)));
        // Only the memory request changes, which only the record shows.
        let mut new = pod(json!({"requests": {"cpu": "100m", "memory": "512Mi"}}));
        new["spec"]["containers"][0]["resizePolicy"] =
            json!([{"resourceName": "memory", "restartPolicy": "RestartContainer"}]);
        let container = new["spec"]["containers"][0].clone();
        assert_eq!(
            change(&new, &container, &status, Some(&applied)),
            Change::Restart
        );
        // Smaller limits are checked against the usage first.
        let limited = pod(json!({"requests": {"cpu": "100m"}, "limits": {"memory": "64Mi"}}));
        let container = limited["spec"]["containers"][0].clone();
        let Change::Update { is_lower, .. } = change(&limited, &container, &status, Some(&applied))
        else {
            panic!("an update");
        };
        assert!(is_lower);
    }

    #[test]
    fn a_lost_file_is_restored_from_the_status() {
        let directory = tempfile::tempdir().expect("directory");
        let capacity = json!({"cpu": "2", "memory": "1Gi"});
        let mut asked = pod(json!({"requests": {"cpu": "3"}}));
        asked["status"]["containerStatuses"] =
            json!([{"name": "main", "resources": {"requests": {"cpu": "1"}}}]);
        let (granted, pending) =
            allocate(directory.path(), &asked, &capacity, &[]).expect("allocate");
        assert_eq!(granted["main"]["requests"]["cpu"], "1");
        assert_eq!(pending.map(|(reason, _)| reason), Some("Infeasible"));
        assert_eq!(load(directory.path()), Some(granted));
    }

    #[test]
    fn the_view_has_the_granted_resources() {
        let asked = pod(json!({"requests": {"cpu": "2"}}));
        let mut allocation = Allocation::new();
        allocation.insert("main".to_owned(), json!({"requests": {"cpu": "1"}}));
        let view = view(&asked, &allocation);
        assert_eq!(
            view["spec"]["containers"][0]["resources"]["requests"]["cpu"],
            "1"
        );
        assert_eq!(
            shown(&view["spec"]["containers"][0]),
            json!({"requests": {"cpu": "1"}})
        );
    }
}
