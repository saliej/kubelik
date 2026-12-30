//! Assigns Pods to nodes.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Value, json};

use super::pods::{is_active, is_finished};
use super::volumes::{NODE_ANNOTATION, Storage, claims_of, is_owned_by, is_reachable, select_node};
use super::{EventKind, Pass, condition, name, namespace, number, record, scope_of, uid};
use crate::api::document::{at, is_deleting, items, now_timestamp, text};
use crate::api::{
    ApiError, DeleteOptions, FieldValidation, NODES, PODS, Part, PatchType, quantity, reserved,
    totals,
};

const COMPONENT: &str = "default-scheduler";

/// A node and what its Pods use.
struct Node<'a> {
    document: &'a Value,
    pods: Vec<&'a Value>,
    requested: HashMap<String, f64>,
    host_ports: Vec<HostPort>,
}

impl<'a> Node<'a> {
    fn new(document: &'a Value, pods: impl IntoIterator<Item = &'a Value>) -> Self {
        let mut node = Self {
            document,
            pods: Vec::new(),
            requested: HashMap::new(),
            host_ports: Vec::new(),
        };
        pods.into_iter().for_each(|pod| node.add(pod));
        node
    }

    fn add(&mut self, pod: &'a Value) {
        for (resource, amount) in reserved(pod) {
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

    let has_claims = waiting.iter().any(|pod| claims_of(pod).next().is_some());
    let storage = has_claims.then(|| Storage::load(pass)).transpose()?;
    let mut assigned = Vec::new();
    // They need their place until they are gone, but nobody has to make room for them any more.
    let mut victims_before = HashSet::new();
    for pod in waiting {
        // Only drivers can allocate devices, and kubelik has none.
        if crate::api::devices::claims_devices(pod) {
            let total = nodes.len();
            let message = format!(
                "0/{total} nodes are available: {total} cannot allocate devices, because kubelik \
                 has no drivers for resource claims."
            );
            let result = explain(pass, pod, &message);
            pass.check(pod, result);
            continue;
        }
        let claims = match &storage {
            Some(storage) => Claims::of(pod, storage, &pods, &assigned),
            None => Ok(Claims::default()),
        };
        let claims = match claims {
            Ok(claims) => claims,
            Err(message) => {
                let message = format!("0/{} nodes are available: {message}.", nodes.len());
                let result = explain(pass, pod, &message);
                pass.check(pod, result);
                continue;
            }
        };
        let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
        let mut suitable = Vec::new();
        for (index, node) in nodes.iter().enumerate() {
            match obstacle(pod, node).or_else(|| claims.obstacle(node.document)) {
                Some(reason) => *reasons.entry(reason).or_default() += 1,
                None => suitable.push(index),
            }
        }
        // A volume can already be on its way to a node.
        let is_selected = |index: &usize| claims.is_selected(nodes[*index].document);
        let best = suitable
            .into_iter()
            .min_by_key(|index| (!is_selected(index), rank(pod, &nodes[*index])));
        let result = if let Some(index) = best {
            let node = nodes[index].document;
            // The Pod has to wait for its volumes, which can depend on the node.
            let result = if claims.unbound.is_empty() {
                assigned.push(pod);
                assign(pass, pod, node)
            } else {
                let mut unbound = claims.unbound.iter();
                unbound.try_for_each(|claim| select_node(pass, claim, name(node)))
            };
            if result.is_ok() {
                nodes[index].add(pod);
            }
            result
        } else {
            let result = explain(pass, pod, &describe(nodes.len(), &reasons));
            let preemption = match make_place(pod, &nodes, &claims, &victims_before) {
                Some((index, victims)) => {
                    let result = preempt(pass, pod, nodes[index].document, &victims);
                    victims_before.extend(victims.iter().map(|victim| uid(victim)));
                    // Pods with a lower priority must not take what becomes free.
                    nodes[index].add(pod);
                    result
                }
                None => nominate(pass, pod, &Value::Null),
            };
            result.and(preemption)
        };
        pass.check(pod, result);
    }
    Ok(())
}

/// What the volumes of a Pod require of its node.
#[derive(Default)]
struct Claims<'a> {
    storage: Option<&'a Storage>,
    /// Volumes that exist.
    volumes: Vec<&'a Value>,
    /// Claims that get their volume when the node is known.
    unbound: Vec<&'a Value>,
}

impl<'a> Claims<'a> {
    /// `assigned` has the Pods that only got their node after `pods` was loaded. The error explains
    /// why no node is possible yet.
    fn of(
        pod: &Value,
        storage: &'a Storage,
        pods: &[Value],
        assigned: &[&Value],
    ) -> Result<Self, String> {
        let mut claims = Self {
            storage: Some(storage),
            ..Self::default()
        };
        for (claim_name, is_ephemeral) in claims_of(pod) {
            let Some(claim) = storage.claim(namespace(pod), &claim_name) else {
                return Err(if is_ephemeral {
                    format!(
                        "waiting for ephemeral volume controller to create the \
                         persistentvolumeclaim {claim_name:?}"
                    )
                } else {
                    format!("persistentvolumeclaim {claim_name:?} not found")
                });
            };
            if is_deleting(claim) {
                return Err(format!(
                    "persistentvolumeclaim {claim_name:?} is being deleted"
                ));
            }
            if is_ephemeral && !is_owned_by(claim, pod) {
                return Err(format!(
                    "PVC {}/{claim_name} was not created for pod {}/{} (pod is not owner)",
                    namespace(pod),
                    namespace(pod),
                    name(pod)
                ));
            }
            let is_exclusive = items(at(claim, &["spec", "accessModes"]))
                .iter()
                .any(|mode| mode == "ReadWriteOncePod");
            let has_node = |other: &&Value| {
                !text(other, &["spec", "nodeName"]).is_empty() && !is_finished(other)
            };
            let mut users = pods.iter().filter(has_node).chain(assigned.iter().copied());
            let is_used = |other: &Value| {
                namespace(other) == namespace(pod)
                    && claims_of(other).any(|(used, _)| used == claim_name)
            };
            if is_exclusive && users.any(is_used) {
                return Err(
                    "node has pod using PersistentVolumeClaim with the same name and \
                     ReadWriteOncePod access mode"
                        .to_owned(),
                );
            }
            match text(claim, &["status", "phase"]) {
                "Bound" => {
                    let volume_name = text(claim, &["spec", "volumeName"]);
                    let volume = storage.volume(volume_name).ok_or_else(|| {
                        format!(
                            "persistentvolumeclaim {claim_name:?} bound to non-existent \
                             persistentvolume {volume_name:?}"
                        )
                    })?;
                    claims.volumes.push(volume);
                }
                "Lost" => {
                    return Err(format!(
                        "persistentvolumeclaim {claim_name:?} bound to non-existent \
                         persistentvolume {:?}",
                        text(claim, &["spec", "volumeName"])
                    ));
                }
                _ if storage.is_delayed(claim) => claims.unbound.push(claim),
                _ => {
                    return Err("pod has unbound immediate PersistentVolumeClaims".to_owned());
                }
            }
        }
        Ok(claims)
    }

    fn obstacle(&self, node: &Value) -> Option<String> {
        if !self.volumes.iter().all(|volume| is_reachable(volume, node)) {
            return Some("node(s) didn't match PersistentVolume's node affinity".to_owned());
        }
        let storage = self.storage?;
        let has_volume = |claim: &&Value| match storage.reserved(claim) {
            Some(volume) => is_reachable(volume, node),
            None => storage.can_provision(claim) || storage.matching(claim, Some(node)).is_some(),
        };
        if !self.unbound.iter().all(has_volume) {
            let reason = "node(s) didn't find available persistent volumes to bind";
            return Some(reason.to_owned());
        }
        None
    }

    fn is_selected(&self, node: &Value) -> bool {
        self.unbound
            .iter()
            .any(|claim| text(claim, &["metadata", "annotations", NODE_ANNOTATION]) == name(node))
    }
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
fn make_place<'a>(
    pod: &Value,
    nodes: &[Node<'a>],
    claims: &Claims,
    victims_before: &HashSet<&str>,
) -> Option<(usize, Vec<&'a Value>)> {
    let limit = priority(pod);
    let may_preempt = at(pod, &["spec", "preemptionPolicy"]) != "Never";
    let options = nodes.iter().enumerate().filter_map(|(index, node)| {
        let stays = |pod: &&Value| !is_deleting(pod) && !victims_before.contains(uid(pod));
        let pods = node.pods.iter().copied().filter(stays);
        // Pods that wait for a place on this node in the same pass have at least this priority.
        let (mut lower, keep): (Vec<_>, Vec<_>) =
            pods.partition(|other| may_preempt && priority(other) < limit);
        let mut trial = Node::new(node.document, keep.iter().copied());
        if obstacle(pod, &trial).is_some() || claims.obstacle(node.document).is_some() {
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

/// Remember the node where a Pod gets a place, or forget it.
fn nominate(pass: &Pass, pod: &Value, node_name: &Value) -> Result<(), ApiError> {
    let present = text(pod, &["status", "nominatedNodeName"]);
    if present == node_name.as_str().unwrap_or_default() {
        return Ok(());
    }
    let status = json!({"status": {"nominatedNodeName": node_name}});
    pass.patch(&PODS, pod, Part::Status, status).map(drop)
}

/// Delete Pods so that a more important one can run on their node.
fn preempt(pass: &Pass, pod: &Value, node: &Value, victims: &[&Value]) -> Result<(), ApiError> {
    let node_name = name(node);
    nominate(pass, pod, &json!(node_name))?;
    for victim in victims {
        let message = format!("Preempted by pod {} on node {node_name}", uid(pod));
        let condition = json!({"metadata": {"uid": uid(victim)}, "status": {"conditions": [{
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

/// Count for how many nodes there is each reason.
fn describe(total: usize, reasons: &BTreeMap<String, usize>) -> String {
    if total == 0 {
        return "no nodes available to schedule pods".to_owned();
    }
    let reasons: Vec<_> = reasons
        .iter()
        .map(|(reason, count)| format!("{count} {reason}"))
        .collect();
    format!("0/{total} nodes are available: {}.", reasons.join(", "))
}

/// Tell the user why a Pod is waiting.
fn explain(pass: &Pass, pod: &Value, message: &str) -> Result<(), ApiError> {
    let previous = condition(pod, "PodScheduled");
    if previous.is_some_and(|previous| previous["message"] == message) {
        return Ok(());
    }
    let status = json!({"metadata": {"uid": uid(pod)}, "status": {"conditions": [{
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
        message,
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
    let is_used = |port: HostPort| {
        let mut used = node.host_ports.iter();
        used.any(|used| used.conflicts_with(&port))
    };
    if host_ports(pod).any(is_used) {
        return Some("node(s) didn't have free ports for the requested pod ports".to_owned());
    }
    let allocatable = at(document, &["status", "allocatable"]);
    let capacity = |resource: &str| allocatable.get(resource).and_then(quantity);
    #[expect(clippy::cast_precision_loss, reason = "there are not that many pods")]
    if capacity("pods").is_some_and(|limit| (node.pods.len() + 1) as f64 > limit) {
        return Some("Too many pods".to_owned());
    }
    let mut requests: Vec<_> = totals(pod, "requests").into_iter().collect();
    requests.sort_by(|a, b| a.0.cmp(&b.0));
    requests.into_iter().find_map(|(resource, amount)| {
        let used = node.requested.get(&resource).copied().unwrap_or(0.0);
        let free = capacity(&resource).unwrap_or(0.0) - used;
        // The tolerance hides rounding errors of sums like 0.1 + 0.2.
        (amount > 0.0 && amount > free * (1.0 + 1e-9)).then(|| format!("Insufficient {resource}"))
    })
}

pub(crate) fn is_tolerated(pod: &Value, taint: &Value) -> bool {
    items(at(pod, &["spec", "tolerations"]))
        .iter()
        .any(|toleration| tolerates(toleration, taint))
}

pub(crate) fn tolerates(toleration: &Value, taint: &Value) -> bool {
    let get = |key: &str| text(toleration, &[key]);
    let same = |key: &str| get(key) == text(taint, &[key]);
    let effect_matches = get("effect").is_empty() || same("effect");
    effect_matches
        && match get("operator") {
            "Exists" => get("key").is_empty() || same("key"),
            "" | "Equal" => same("key") && same("value"),
            _ => false,
        }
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
    has_labels && (required.is_null() || matches_node_selector(required, node))
}

/// Whether a node fulfils one of the terms of a selector for nodes.
pub(super) fn matches_node_selector(selector: &Value, node: &Value) -> bool {
    items(&selector["nodeSelectorTerms"])
        .iter()
        .any(|term| matches_term(term, node))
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

/// A port of the host that a Pod uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostPort {
    pub(crate) protocol: String,
    /// `None` stands for all addresses of the host.
    address: Option<String>,
    pub(crate) number: i64,
}

impl HostPort {
    /// Whether two Pods cannot have these ports at the same time.
    pub(crate) fn conflicts_with(&self, other: &Self) -> bool {
        let is_everywhere = self.address.is_none() || other.address.is_none();
        self.number == other.number
            && self.protocol == other.protocol
            && (is_everywhere || self.address == other.address)
    }
}

/// Whether an address of a port stands for all addresses of the host.
pub(crate) fn is_everywhere(address: &str) -> bool {
    ["", "0.0.0.0", "::"].contains(&address)
}

/// The ports of the host that a Pod uses.
pub(crate) fn host_ports(pod: &Value) -> impl Iterator<Item = HostPort> {
    items(at(pod, &["spec", "containers"]))
        .iter()
        .flat_map(|container| items(&container["ports"]))
        .filter_map(|port| {
            let address = text(port, &["hostIP"]);
            Some(HostPort {
                protocol: text(port, &["protocol"]).to_owned(),
                address: (!is_everywhere(address)).then(|| address.to_owned()),
                number: port["hostPort"].as_i64().filter(|number| *number > 0)?,
            })
        })
}
