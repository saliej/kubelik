//! Keeps one Pod per suitable node for each DaemonSet.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use time::Duration;

use super::pods::{self, is_finished};
use super::revisions::{self, HASH_LABEL, has_version};
use super::scheduler::{is_selected, is_tolerated};
use super::{Pass, is_available, is_ready, number};
use crate::api::document::{at, is_deleting, items, name, parse_timestamp, text};
use crate::api::{ApiError, CONTROLLER_REVISIONS, DAEMON_SETS, NODES, PODS, Part, share};

const COMPONENT: &str = "daemonset-controller";
const REQUIRED: &str = "requiredDuringSchedulingIgnoredDuringExecution";
/// A Pod that failed stays at least this long, so that the replacements do not follow too fast.
const FAILURE_DELAY: Duration = Duration::seconds(10);

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    let sets = pass.list(&DAEMON_SETS)?;
    if sets.is_empty() {
        return Ok(());
    }
    let nodes = pass.list(&NODES)?;
    let all_revisions = pass.list(&CONTROLLER_REVISIONS)?;
    let all_pods = pass.list(&PODS)?;
    for set in sets.iter().filter(|set| !is_deleting(set)) {
        let result = reconcile_one(pass, set, &nodes, &all_revisions, &all_pods);
        pass.check(set, result);
    }
    Ok(())
}

/// The Pods of one node. There can be several during an update.
#[derive(Default)]
struct Place<'a> {
    new: Vec<&'a Value>,
    old: Vec<&'a Value>,
    stopping: usize,
}

#[derive(Default)]
struct Counts {
    desired: usize,
    current: usize,
    ready: usize,
    available: usize,
    updated: usize,
    misscheduled: usize,
}

fn reconcile_one(
    pass: &mut Pass,
    set: &Value,
    nodes: &[Value],
    all_revisions: &[Value],
    all_pods: &[Value],
) -> Result<(), ApiError> {
    let own = pods::claim(pass, set, all_pods, |pod| !node_of(pod).is_empty())?;
    let mut own_revisions = revisions::claim(pass, set, all_revisions)?;
    let update = revisions::update(pass, &DAEMON_SETS, set, &mut own_revisions)?;
    let version = text(&update, &["metadata", "labels", HASH_LABEL]).to_owned();
    let template = with_tolerations(at(set, &["spec", "template"]));

    let mut places: BTreeMap<&str, Place> = BTreeMap::new();
    for pod in &own {
        let place = places.entry(node_of(pod)).or_default();
        if is_deleting(pod) {
            place.stopping += 1;
        } else if has_version(pod, &version) {
            place.new.push(pod);
        } else {
            place.old.push(pod);
        }
    }
    let min_ready = number(set, &["spec", "minReadySeconds"]);
    let mut counts = Counts::default();
    let mut missing = Vec::new();
    let mut delete = Vec::new();
    let mut wanted = Vec::new();
    for node in nodes.iter().filter(|node| !is_deleting(node)) {
        let mut place = places.remove(name(node)).unwrap_or_default();
        let has_pods = !place.new.is_empty() || !place.old.is_empty();
        let (should_start, should_stay) = suitability(&template, node);
        if !should_start {
            counts.misscheduled += usize::from(has_pods);
            if !should_stay {
                delete.extend(place.new.drain(..).chain(place.old.drain(..)));
            }
            continue;
        }
        counts.desired += 1;
        counts.current += usize::from(has_pods);
        for list in [&mut place.new, &mut place.old] {
            let finished: Vec<_> = list.extract_if(.., |pod| is_finished(pod)).collect();
            for pod in finished {
                let created = text(pod, &["metadata", "creationTimestamp"]);
                let end = parse_timestamp(created).map(|time| time + FAILURE_DELAY);
                match end.filter(|end| *end > pass.now) {
                    Some(end) => {
                        pass.wake_at(end);
                        // Occupies the node until then.
                        place.stopping += 1;
                    }
                    None => delete.push(pod),
                }
            }
            // If there are several, one that works stays, and otherwise the oldest.
            list.sort_by_key(|pod| {
                let created = text(pod, &["metadata", "creationTimestamp"]);
                (
                    !is_ready(pod),
                    text(pod, &["spec", "nodeName"]).is_empty(),
                    created,
                    name(pod),
                )
            });
            delete.extend(list.split_off(list.len().min(1)));
        }
        wanted.push((name(node), place));
    }
    // Their nodes are gone.
    delete.extend(
        places
            .into_values()
            .flat_map(|place| [place.new, place.old])
            .flatten(),
    );
    let mut plan = Vec::new();
    for (node, place) in wanted {
        let new = place.new.first().copied();
        let old = place.old.first().copied();
        let new_works = new.is_some_and(|pod| is_available(pass, pod, min_ready));
        let old_works = old.is_some_and(|pod| is_available(pass, pod, min_ready));
        counts.updated += usize::from(new.is_some());
        counts.ready += usize::from([new, old].iter().flatten().any(|pod| is_ready(pod)));
        counts.available += usize::from(new_works || old_works);
        plan.push(Step {
            node,
            new,
            old,
            new_works,
            old_works,
            is_stopping: place.stopping > 0,
        });
    }
    advance(set, &counts, &plan, &mut missing, &mut delete);

    let mut result = Ok(());
    for pod in delete {
        result = result.and(pods::delete(pass, set, COMPONENT, pod));
    }
    for node in missing.into_iter().take(pods::BATCH) {
        let pod = new_pod(set, &template, &version, node);
        result = result.and(pods::create(pass, set, COMPONENT, pod));
    }
    report(pass, set, &counts)?;
    result?;
    let is_used = |revision: &Value| {
        let version = text(revision, &["metadata", "labels", HASH_LABEL]);
        name(revision) == name(&update) || own.iter().any(|pod| has_version(pod, version))
    };
    revisions::remove_old(pass, set, &own_revisions, is_used)
}

/// The state of one suitable node.
struct Step<'a> {
    node: &'a str,
    new: Option<&'a Value>,
    old: Option<&'a Value>,
    new_works: bool,
    old_works: bool,
    is_stopping: bool,
}

/// Decide where Pods are missing, and which old ones to replace within the limits of the strategy.
fn advance<'a>(
    set: &Value,
    counts: &Counts,
    plan: &[Step<'a>],
    missing: &mut Vec<&'a str>,
    delete: &mut Vec<&'a Value>,
) {
    let strategy = at(set, &["spec", "updateStrategy"]);
    let is_rolling = strategy["type"] == "RollingUpdate";
    let total = i64::try_from(counts.desired).unwrap_or(0);
    let limit = |key: &str| {
        let limit = share(at(strategy, &["rollingUpdate", key]), total, true);
        usize::try_from(limit.unwrap_or(0)).unwrap_or(0)
    };
    let (max_unavailable, max_surge) = (limit("maxUnavailable"), limit("maxSurge"));
    let mut unavailable = counts.desired - counts.available;
    // Old Pods that are shutting down still use resources.
    let mut surge = plan
        .iter()
        .filter(|step| step.new.is_some() && (step.old.is_some() || step.is_stopping))
        .count();
    for step in plan {
        let Some(old) = step.old else {
            if step.new.is_none() && !step.is_stopping {
                missing.push(step.node);
            }
            continue;
        };
        if step.new_works {
            delete.push(old);
        } else if !is_rolling || step.new.is_some() {
            // Users delete the Pod themselves, or the new one is not available yet.
        } else if max_surge > 0 {
            // A Pod that does not work can have company without counting.
            if (!step.old_works || surge < max_surge) && !step.is_stopping {
                surge += usize::from(step.old_works);
                missing.push(step.node);
            }
        } else if !step.old_works {
            delete.push(old);
        } else if unavailable < max_unavailable {
            unavailable += 1;
            delete.push(old);
        }
    }
}

/// The node of a Pod, or the one that it is meant for.
fn node_of(pod: &Value) -> &str {
    let node = text(pod, &["spec", "nodeName"]);
    if !node.is_empty() {
        return node;
    }
    let path = [
        "spec",
        "affinity",
        "nodeAffinity",
        REQUIRED,
        "nodeSelectorTerms",
    ];
    let terms = items(at(pod, &path)).iter();
    let mut fields = terms.flat_map(|term| items(&term["matchFields"]));
    let field = fields.find(|field| field["key"] == "metadata.name");
    let values = field.map_or(&[][..], |field| items(&field["values"]));
    values.first().and_then(Value::as_str).unwrap_or_default()
}

/// Whether a Pod should start on a node, and whether it may stay there if it already runs.
fn suitability(template: &Value, node: &Value) -> (bool, bool) {
    if !is_selected(template, node) {
        return (false, false);
    }
    let taints = items(at(node, &["spec", "taints"])).iter();
    let mut effects = taints
        .filter(|taint| !is_tolerated(template, taint))
        .map(|taint| text(taint, &["effect"]))
        .filter(|effect| *effect != "PreferNoSchedule")
        .peekable();
    let should_start = effects.peek().is_none();
    (should_start, effects.all(|effect| effect != "NoExecute"))
}

/// These Pods also run on nodes with problems, like in upstream.
fn with_tolerations(template: &Value) -> Value {
    let mut template = template.clone();
    let mut tolerations = items(at(&template, &["spec", "tolerations"])).to_vec();
    let mut add = |key: &str, effect: &str| {
        let key = format!("node.kubernetes.io/{key}");
        let toleration = json!({"key": key, "operator": "Exists", "effect": effect});
        if !tolerations.contains(&toleration) {
            tolerations.push(toleration);
        }
    };
    add("not-ready", "NoExecute");
    add("unreachable", "NoExecute");
    for key in [
        "disk-pressure",
        "memory-pressure",
        "pid-pressure",
        "unschedulable",
    ] {
        add(key, "NoSchedule");
    }
    if at(&template, &["spec", "hostNetwork"]) == true {
        add("network-unavailable", "NoSchedule");
    }
    template["spec"]["tolerations"] = tolerations.into();
    template
}

fn new_pod(set: &Value, template: &Value, version: &str, node: &str) -> Value {
    let mut source = set.clone();
    source["spec"]["template"] = template.clone();
    let mut pod = pods::from_template(&source);
    pod["metadata"]["labels"][HASH_LABEL] = version.into();
    // The scheduler assigns the Pod, but it has no choice. The other conditions already hold.
    let field = json!({"key": "metadata.name", "operator": "In", "values": [node]});
    pod["spec"]["affinity"]["nodeAffinity"][REQUIRED] =
        json!({"nodeSelectorTerms": [{"matchFields": [field]}]});
    pod
}

fn report(pass: &Pass, set: &Value, counts: &Counts) -> Result<(), ApiError> {
    let status = json!({
        "observedGeneration": set["metadata"]["generation"],
        "desiredNumberScheduled": counts.desired,
        "currentNumberScheduled": counts.current,
        "updatedNumberScheduled": counts.updated,
        "numberMisscheduled": counts.misscheduled,
        "numberReady": counts.ready,
        "numberAvailable": counts.available,
        "numberUnavailable": counts.desired - counts.available,
    });
    pass.patch(&DAEMON_SETS, set, Part::Status, json!({"status": status}))?;
    Ok(())
}
