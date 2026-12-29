//! Assigns Pods to nodes.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Value, json};

use super::pods::is_active;
use super::{EventKind, Pass, condition, name, namespace, record, scope_of};
use crate::api::document::{at, is_deleting, items, now_timestamp, text};
use crate::api::{ApiError, FieldValidation, NODES, PODS, Part, PatchType, quantity};

const COMPONENT: &str = "default-scheduler";

/// What the Pods on a node already use.
struct Node {
    document: Value,
    requested: HashMap<String, f64>,
    pods: usize,
    host_ports: HashSet<(String, i64)>,
}

impl Node {
    fn add(&mut self, pod: &Value) {
        for (resource, amount) in requests(pod) {
            *self.requested.entry(resource).or_default() += amount;
        }
        self.pods += 1;
        self.host_ports.extend(host_ports(pod));
    }
}

pub(super) fn schedule(pass: &mut Pass) -> Result<(), ApiError> {
    let pods = pass.list(&PODS)?;
    let mut waiting: Vec<_> = pods
        .iter()
        .filter(|pod| {
            is_active(pod)
                && text(pod, &["spec", "nodeName"]).is_empty()
                && text(pod, &["spec", "schedulerName"]) == COMPONENT
                && items(at(pod, &["spec", "schedulingGates"])).is_empty()
        })
        .collect();
    if waiting.is_empty() {
        return Ok(());
    }
    waiting.sort_by_key(|pod| text(pod, &["metadata", "creationTimestamp"]));

    let mut nodes: BTreeMap<String, Node> = pass
        .list(&NODES)?
        .into_iter()
        .filter(|node| !is_deleting(node))
        .map(|document| {
            let node = Node {
                requested: HashMap::new(),
                pods: 0,
                host_ports: HashSet::new(),
                document,
            };
            (name(&node.document).to_owned(), node)
        })
        .collect();
    for pod in &pods {
        // Pods that are shutting down still use their resources.
        let is_finished = ["Succeeded", "Failed"].contains(&text(pod, &["status", "phase"]));
        if let Some(node) = nodes.get_mut(text(pod, &["spec", "nodeName"]))
            && !is_finished
        {
            node.add(pod);
        }
    }

    for pod in waiting {
        let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
        let mut best: Option<&mut Node> = None;
        for node in nodes.values_mut() {
            match obstacle(pod, node) {
                Some(reason) => *reasons.entry(reason).or_default() += 1,
                None if best.as_ref().is_none_or(|best| node.pods < best.pods) => best = Some(node),
                None => {}
            }
        }
        let result = match best {
            Some(node) => assign(pass, pod, node),
            None => explain(pass, pod, nodes.len(), &reasons),
        };
        pass.check(pod, result);
    }
    Ok(())
}

fn assign(pass: &Pass, pod: &Value, node: &mut Node) -> Result<(), ApiError> {
    let node_name = name(&node.document);
    let binding = json!({
        "metadata": {"uid": pod["metadata"]["uid"]},
        "target": {"kind": "Node", "name": node_name},
    });
    pass.registry
        .bind(&scope_of(&PODS, pod), name(pod), &binding)?;
    let message = format!(
        "Successfully assigned {}/{} to {node_name}",
        namespace(pod),
        name(pod)
    );
    let kind = EventKind::Normal;
    record(pass.registry, pod, COMPONENT, kind, "Scheduled", &message);
    node.add(pod);
    Ok(())
}

/// Tell the user why a Pod is waiting.
fn explain(
    pass: &Pass,
    pod: &Value,
    total: usize,
    reasons: &BTreeMap<String, usize>,
) -> Result<(), ApiError> {
    let message = if total == 0 {
        "no nodes available to schedule pods".to_owned()
    } else {
        let reasons: Vec<_> = reasons
            .iter()
            .map(|(reason, count)| format!("{count} {reason}"))
            .collect();
        format!("0/{total} nodes are available: {}.", reasons.join(", "))
    };
    let previous = condition(pod, "PodScheduled");
    if previous.is_some_and(|previous| previous["message"] == message) {
        return Ok(());
    }
    let status = json!({"status": {"conditions": [{
        "type": "PodScheduled",
        "status": "False",
        "reason": "Unschedulable",
        "message": message,
        "lastTransitionTime": previous
            .map_or_else(|| json!(now_timestamp()), |previous| previous["lastTransitionTime"].clone()),
    }]}});
    pass.registry.patch(
        &scope_of(&PODS, pod),
        name(pod),
        Part::Status,
        PatchType::Strategic,
        &status,
        FieldValidation::Ignore,
    )?;
    let kind = EventKind::Warning;
    record(
        pass.registry,
        pod,
        COMPONENT,
        kind,
        "FailedScheduling",
        &message,
    );
    Ok(())
}

/// The first reason why a Pod cannot run on a node.
fn obstacle(pod: &Value, node: &Node) -> Option<String> {
    let document = &node.document;
    let is_ready = condition(document, "Ready").is_some_and(|ready| ready["status"] == "True");
    if !is_ready {
        return Some("node(s) were not ready".to_owned());
    }
    let unschedulable = json!({"key": "node.kubernetes.io/unschedulable", "effect": "NoSchedule"});
    if at(document, &["spec", "unschedulable"]) == true && !is_tolerated(pod, &unschedulable) {
        return Some("node(s) were unschedulable".to_owned());
    }
    let taint = items(at(document, &["spec", "taints"]))
        .iter()
        .find(|taint| taint["effect"] != "PreferNoSchedule" && !is_tolerated(pod, taint));
    if let Some(taint) = taint {
        let (key, value) = (text(taint, &["key"]), text(taint, &["value"]));
        return Some(format!(
            "node(s) had untolerated taint(s) {{{key}: {value}}}"
        ));
    }
    if !is_selected(pod, document) {
        return Some("node(s) didn't match Pod's node affinity/selector".to_owned());
    }
    if host_ports(pod).any(|port| node.host_ports.contains(&port)) {
        return Some("node(s) didn't have free ports for the requested pod ports".to_owned());
    }
    let allocatable = at(document, &["status", "allocatable"]);
    let capacity = |resource: &str| allocatable.get(resource).and_then(quantity);
    #[expect(clippy::cast_precision_loss, reason = "there are not that many pods")]
    if capacity("pods").is_some_and(|limit| (node.pods + 1) as f64 > limit) {
        return Some("Too many pods".to_owned());
    }
    let mut requests: Vec<_> = requests(pod).into_iter().collect();
    requests.sort_by(|a, b| a.0.cmp(&b.0));
    requests.into_iter().find_map(|(resource, amount)| {
        let used = node.requested.get(&resource).copied().unwrap_or(0.0);
        let free = capacity(&resource).unwrap_or(0.0) - used;
        // The tolerance hides rounding errors of sums like 0.1 + 0.2.
        (amount > 0.0 && amount > free * (1.0 + 1e-9)).then(|| format!("Insufficient {resource}"))
    })
}

pub(super) fn is_tolerated(pod: &Value, taint: &Value) -> bool {
    items(at(pod, &["spec", "tolerations"]))
        .iter()
        .any(|toleration| {
            let get = |key: &str| text(toleration, &[key]);
            let same = |key: &str| get(key) == text(taint, &[key]);
            let effect_matches = get("effect").is_empty() || same("effect");
            effect_matches
                && match get("operator") {
                    "Exists" => get("key").is_empty() || same("key"),
                    "" | "Equal" => same("key") && same("value"),
                    _ => false,
                }
        })
}

/// Check the node selector and the required node affinity.
pub(super) fn is_selected(pod: &Value, node: &Value) -> bool {
    let labels = at(node, &["metadata", "labels"]);
    let selector = at(pod, &["spec", "nodeSelector"]).as_object();
    let has_labels = selector
        .into_iter()
        .flatten()
        .all(|(key, value)| labels.get(key) == Some(value));
    let path = [
        "spec",
        "affinity",
        "nodeAffinity",
        "requiredDuringSchedulingIgnoredDuringExecution",
    ];
    let required = at(pod, &path);
    has_labels
        && (required.is_null()
            || items(&required["nodeSelectorTerms"]).iter().any(|term| {
                let expressions = items(&term["matchExpressions"]);
                let fields = items(&term["matchFields"]);
                // A term without conditions selects nothing.
                (!expressions.is_empty() || !fields.is_empty())
                    && expressions.iter().all(|expression| {
                        let value = labels.get(text(expression, &["key"]));
                        is_fulfilled(expression, value.and_then(Value::as_str))
                    })
                    && fields.iter().all(|field| {
                        text(field, &["key"]) == "metadata.name"
                            && is_fulfilled(field, Some(name(node)))
                    })
            }))
}

fn is_fulfilled(expression: &Value, value: Option<&str>) -> bool {
    let values = items(&expression["values"]);
    let is_listed = value.is_some_and(|value| values.iter().any(|item| item == value));
    let compare = |is_right: fn(&i64, &i64) -> bool| {
        let actual = value.and_then(|value| value.parse().ok());
        let limit = values.first().and_then(Value::as_str);
        let limit = limit.and_then(|limit| limit.parse().ok());
        matches!((actual, limit), (Some(actual), Some(limit)) if is_right(&actual, &limit))
    };
    match text(expression, &["operator"]) {
        "In" => is_listed,
        "NotIn" => !is_listed,
        "Exists" => value.is_some(),
        "DoesNotExist" => value.is_none(),
        "Gt" => compare(i64::gt),
        "Lt" => compare(i64::lt),
        _ => false,
    }
}

/// The resources that a Pod needs: the sum of its containers, or the largest init container.
fn requests(pod: &Value) -> HashMap<String, f64> {
    let amounts = |container: &Value| -> Vec<(String, f64)> {
        let requests = at(container, &["resources", "requests"]).as_object();
        let requests = requests.into_iter().flatten();
        requests
            .filter_map(|(resource, amount)| Some((resource.clone(), quantity(amount)?)))
            .collect()
    };
    let mut total: HashMap<String, f64> = HashMap::new();
    for container in items(at(pod, &["spec", "containers"])) {
        for (resource, amount) in amounts(container) {
            *total.entry(resource).or_default() += amount;
        }
    }
    // Sidecars are init containers that keep running, before and next to the others.
    let mut sidecars: HashMap<String, f64> = HashMap::new();
    let mut peak: HashMap<String, f64> = HashMap::new();
    for container in items(at(pod, &["spec", "initContainers"])) {
        let is_sidecar = container["restartPolicy"] == "Always";
        for (resource, amount) in amounts(container) {
            let running = sidecars.entry(resource.clone()).or_default();
            let needed = *running + amount;
            if is_sidecar {
                *running = needed;
            }
            let peak = peak.entry(resource).or_default();
            *peak = peak.max(needed);
        }
    }
    for (resource, amount) in sidecars {
        *total.entry(resource).or_default() += amount;
    }
    for (resource, amount) in peak {
        let total = total.entry(resource).or_default();
        *total = total.max(amount);
    }
    for (resource, amount) in at(pod, &["spec", "overhead"])
        .as_object()
        .into_iter()
        .flatten()
    {
        *total.entry(resource.clone()).or_default() += quantity(amount).unwrap_or(0.0);
    }
    total
}

fn host_ports(pod: &Value) -> impl Iterator<Item = (String, i64)> {
    items(at(pod, &["spec", "containers"]))
        .iter()
        .flat_map(|container| items(&container["ports"]))
        .filter_map(|port| {
            let number = port["hostPort"].as_i64().filter(|number| *number > 0)?;
            Some((text(port, &["protocol"]).to_owned(), number))
        })
}
