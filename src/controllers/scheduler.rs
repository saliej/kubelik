//! Assigns Pods to nodes.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Value, json};

use super::pods::is_active;
use super::{EventKind, Pass, condition, name, namespace, number, record, scope_of, uid};
use crate::api::document::{at, is_deleting, items, now_timestamp, text};
use crate::api::{
    ApiError, DeleteOptions, FieldValidation, NODES, PODS, Part, PatchType, quantity,
};

const COMPONENT: &str = "default-scheduler";

/// A node and what its Pods use.
struct Node<'a> {
    document: &'a Value,
    pods: Vec<&'a Value>,
    requested: HashMap<String, f64>,
    host_ports: HashSet<(String, i64)>,
}

impl<'a> Node<'a> {
    fn new(document: &'a Value, pods: impl IntoIterator<Item = &'a Value>) -> Self {
        let mut node = Self {
            document,
            pods: Vec::new(),
            requested: HashMap::new(),
            host_ports: HashSet::new(),
        };
        pods.into_iter().for_each(|pod| node.add(pod));
        node
    }

    fn add(&mut self, pod: &'a Value) {
        for (resource, amount) in requests(pod) {
            *self.requested.entry(resource).or_default() += amount;
        }
        self.host_ports.extend(host_ports(pod));
        self.pods.push(pod);
    }
}

fn priority(pod: &Value) -> i64 {
    number(pod, &["spec", "priority"])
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
    waiting.sort_by_key(|pod| {
        let created = text(pod, &["metadata", "creationTimestamp"]);
        (Reverse(priority(pod)), created)
    });

    // Pods that are shutting down still use their resources.
    let is_finished =
        |pod: &Value| ["Succeeded", "Failed"].contains(&text(pod, &["status", "phase"]));
    let mut places: HashMap<&str, Vec<&Value>> = HashMap::new();
    for pod in pods.iter().filter(|pod| !is_finished(pod)) {
        let place = places.entry(text(pod, &["spec", "nodeName"]));
        place.or_default().push(pod);
    }
    let mut documents = pass.list(&NODES)?;
    documents.retain(|node| !is_deleting(node));
    documents.sort_by(|a, b| name(a).cmp(name(b)));
    let mut nodes: Vec<_> = documents
        .iter()
        .map(|node| Node::new(node, places.remove(name(node)).unwrap_or_default()))
        .collect();

    for pod in waiting {
        let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
        let mut suitable = Vec::new();
        for (index, node) in nodes.iter().enumerate() {
            match obstacle(pod, node) {
                Some(reason) => *reasons.entry(reason).or_default() += 1,
                None => suitable.push(index),
            }
        }
        let best = suitable
            .into_iter()
            .min_by_key(|index| rank(pod, &nodes[*index]));
        let result = if let Some(index) = best {
            let result = assign(pass, pod, nodes[index].document);
            if result.is_ok() {
                nodes[index].add(pod);
            }
            result
        } else {
            let result = explain(pass, pod, nodes.len(), &reasons);
            let place = make_place(pod, &nodes);
            let evictions = place.map(|(index, victims)| {
                let result = preempt(pass, pod, nodes[index].document, &victims);
                // Pods with a lower priority must not take what becomes free.
                nodes[index].add(pod);
                result
            });
            result.and(evictions.unwrap_or(Ok(())))
        };
        pass.check(pod, result);
    }
    Ok(())
}

/// Lower is better: respect taints that are only a wish, then the wishes of the Pod, and then
/// spread Pods evenly.
fn rank(pod: &Value, node: &Node) -> (usize, Reverse<i64>, usize) {
    let taints = items(at(node.document, &["spec", "taints"])).iter();
    let unwanted = taints
        .filter(|taint| taint["effect"] == "PreferNoSchedule" && !is_tolerated(pod, taint))
        .count();
    let path = [
        "spec",
        "affinity",
        "nodeAffinity",
        "preferredDuringSchedulingIgnoredDuringExecution",
    ];
    let wishes = items(at(pod, &path)).iter();
    let weight = wishes
        .filter(|wish| matches_term(&wish["preference"], node.document))
        .filter_map(|wish| wish["weight"].as_i64())
        .sum();
    (unwanted, Reverse(weight), node.pods.len())
}

/// Find a node where a Pod fits after others with a lower priority are gone, and those that have to
/// go. There are none if it is enough to wait for Pods that already shut down.
fn make_place<'a>(pod: &Value, nodes: &[Node<'a>]) -> Option<(usize, Vec<&'a Value>)> {
    let limit = priority(pod);
    let may_preempt = at(pod, &["spec", "preemptionPolicy"]) != "Never";
    let options = nodes.iter().enumerate().filter_map(|(index, node)| {
        let pods = node.pods.iter().copied().filter(|pod| !is_deleting(pod));
        // Pods that wait for a place on this node in the same pass have at least this priority.
        let (mut lower, keep): (Vec<_>, Vec<_>) =
            pods.partition(|other| may_preempt && priority(other) < limit);
        let mut trial = Node::new(node.document, keep.iter().copied());
        if obstacle(pod, &trial).is_some() {
            return None;
        }
        // Keep as many as possible, the most important ones first.
        lower.sort_by_key(|pod| {
            let created = text(pod, &["metadata", "creationTimestamp"]);
            (Reverse(priority(pod)), created)
        });
        let mut kept = keep;
        let mut victims = Vec::new();
        for other in lower {
            kept.push(other);
            trial = Node::new(node.document, kept.iter().copied());
            if obstacle(pod, &trial).is_some() {
                kept.pop();
                victims.push(other);
            }
        }
        Some((index, victims))
    });
    options.min_by_key(|(_, victims)| {
        let highest = victims.iter().map(|pod| priority(pod)).max();
        (highest, victims.len())
    })
}

/// Delete Pods so that a more important one can run on their node.
fn preempt(pass: &Pass, pod: &Value, node: &Value, victims: &[&Value]) -> Result<(), ApiError> {
    let node_name = name(node);
    if text(pod, &["status", "nominatedNodeName"]) != node_name {
        let status = json!({"status": {"nominatedNodeName": node_name}});
        pass.patch(&PODS, pod, Part::Status, status)?;
    }
    for victim in victims {
        let message = format!("Preempted by pod {} on node {node_name}", uid(pod));
        let condition = json!({"status": {"conditions": [{
            "type": "DisruptionTarget",
            "observedGeneration": victim["metadata"]["generation"],
            "status": "True",
            "reason": "PreemptionByScheduler",
            "message": format!("{COMPONENT}: preempting to accommodate a higher priority pod"),
            "lastTransitionTime": now_timestamp(),
        }]}});
        let scope = scope_of(&PODS, victim);
        pass.registry.patch(
            &scope,
            name(victim),
            Part::Status,
            PatchType::Strategic,
            &condition,
            FieldValidation::Ignore,
        )?;
        let kind = EventKind::Normal;
        record(
            pass.registry,
            victim,
            COMPONENT,
            kind,
            "Preempted",
            &message,
        );
        let options = DeleteOptions {
            uid: Some(uid(victim).to_owned()),
            ..DeleteOptions::default()
        };
        pass.registry.delete(&scope, name(victim), &options)?;
    }
    Ok(())
}

fn assign(pass: &Pass, pod: &Value, node: &Value) -> Result<(), ApiError> {
    let node_name = name(node);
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
        "observedGeneration": pod["metadata"]["generation"],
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
    let document = node.document;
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
    if capacity("pods").is_some_and(|limit| (node.pods.len() + 1) as f64 > limit) {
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
            || items(&required["nodeSelectorTerms"])
                .iter()
                .any(|term| matches_term(term, node)))
}

/// Whether a node fulfils all conditions of a term.
fn matches_term(term: &Value, node: &Value) -> bool {
    let labels = at(node, &["metadata", "labels"]);
    let expressions = items(&term["matchExpressions"]);
    let fields = items(&term["matchFields"]);
    // A term without conditions selects nothing.
    (!expressions.is_empty() || !fields.is_empty())
        && expressions.iter().all(|expression| {
            let value = labels.get(text(expression, &["key"]));
            is_fulfilled(expression, value.and_then(Value::as_str))
        })
        && fields.iter().all(|field| {
            text(field, &["key"]) == "metadata.name" && is_fulfilled(field, Some(name(node)))
        })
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

/// The protocols and numbers of the ports of the host that a Pod uses.
pub(crate) fn host_ports(pod: &Value) -> impl Iterator<Item = (String, i64)> {
    items(at(pod, &["spec", "containers"]))
        .iter()
        .flat_map(|container| items(&container["ports"]))
        .filter_map(|port| {
            let number = port["hostPort"].as_i64().filter(|number| *number > 0)?;
            Some((text(port, &["protocol"]).to_owned(), number))
        })
}
