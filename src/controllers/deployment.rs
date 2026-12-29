//! Replaces Pods step by step when a Deployment changes.
//!
//! Each version of the Pod template has a ReplicaSet. A rollout moves replicas from the old ones to
//! the new one within the limits of the strategy.

use serde_json::{Value, json};
use time::Duration;

use super::recorder::hash;
use super::{
    EventKind, Pass, condition, controller_uid, namespace, number, owner_reference, record,
    scope_of, uid,
};
use crate::api::document::{at, is_deleting, items, name, now_timestamp, parse_timestamp, text};
use crate::api::{
    ApiError, DEPLOYMENTS, DeleteOptions, FieldValidation, PODS, Part, REPLICA_SETS,
    matches_labels, share,
};

const COMPONENT: &str = "deployment-controller";
const HASH_LABEL: &str = "pod-template-hash";
const REVISION: &str = "deployment.kubernetes.io/revision";
const LAST_APPLIED: &str = "kubectl.kubernetes.io/last-applied-configuration";

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    let deployments = pass.list(&DEPLOYMENTS)?;
    let sets = pass.list(&REPLICA_SETS)?;
    for deployment in deployments.iter().filter(|item| !is_deleting(item)) {
        let result = reconcile_one(pass, deployment, &sets);
        pass.check(deployment, result);
    }
    Ok(())
}

fn replicas(object: &Value) -> i64 {
    number(object, &["spec", "replicas"])
}

fn revision(object: &Value) -> i64 {
    let text = text(object, &["metadata", "annotations", REVISION]);
    text.parse().unwrap_or(0)
}

fn reconcile_one(pass: &mut Pass, deployment: &Value, sets: &[Value]) -> Result<(), ApiError> {
    let mut old = own_sets(pass, deployment, sets)?;
    old.sort_by_key(revision);
    let template = at(deployment, &["spec", "template"]);
    let is_paused = at(deployment, &["spec", "paused"]) == true;
    let position = old.iter().position(|set| is_same_template(set, template));
    let mut new = position.map(|position| old.remove(position));
    let latest = old.last().map_or(0, revision);

    match &mut new {
        // Returning to an earlier version makes it the latest again.
        Some(set) if revision(set) <= latest && !is_paused => {
            let patch = json!({"metadata": {"annotations": {REVISION: (latest + 1).to_string()}}});
            *set = pass.patch(&REPLICA_SETS, set, Part::Main, patch)?;
        }
        Some(_) => {}
        None if is_paused => {}
        None => new = Some(create_set(pass, deployment, latest + 1)?),
    }
    if let Some(set) = &new {
        let patch = json!({"metadata": {"annotations": {REVISION: revision(set).to_string()}}});
        pass.patch(&DEPLOYMENTS, deployment, Part::Main, patch)?;
    }

    let is_recreate = text(deployment, &["spec", "strategy", "type"]) == "Recreate";
    if is_recreate && !is_paused {
        recreate(pass, deployment, new.as_mut(), &mut old)?;
    } else if is_paused || !is_rolling_out(&old) {
        scale_directly(pass, deployment, new.as_mut(), &mut old)?;
    } else {
        roll(pass, deployment, new.as_mut(), &mut old)?;
    }
    update_status(pass, deployment, new.as_ref(), &old)?;
    if !is_paused {
        remove_old_sets(pass, deployment, &old)?;
    }
    Ok(())
}

/// Find the ReplicaSets of a Deployment, and take over those without an owner.
fn own_sets(pass: &Pass, deployment: &Value, sets: &[Value]) -> Result<Vec<Value>, ApiError> {
    let selector = at(deployment, &["spec", "selector"]);
    let mut own = Vec::new();
    for set in sets {
        if namespace(set) != namespace(deployment) || is_deleting(set) {
            continue;
        }
        if controller_uid(set) == Some(uid(deployment)) {
            own.push(set.clone());
        } else if controller_uid(set).is_none()
            && matches_labels(selector, at(set, &["metadata", "labels"])).unwrap_or(false)
        {
            let references = items(at(set, &["metadata", "ownerReferences"])).iter();
            let reference = owner_reference(deployment);
            let all: Vec<_> = references.chain([&reference]).collect();
            let patch = json!({"metadata": {"ownerReferences": all}});
            own.push(pass.patch(&REPLICA_SETS, set, Part::Main, patch)?);
        }
    }
    Ok(own)
}

fn is_same_template(set: &Value, template: &Value) -> bool {
    let mut actual = at(set, &["spec", "template"]).clone();
    if let Some(labels) = actual
        .pointer_mut("/metadata/labels")
        .and_then(Value::as_object_mut)
    {
        labels.remove(HASH_LABEL);
    }
    actual == *template
}

fn create_set(pass: &Pass, deployment: &Value, revision: i64) -> Result<Value, ApiError> {
    let mut template = at(deployment, &["spec", "template"]).clone();
    // Different templates can have the same hash. The count makes the next attempt differ.
    let collisions = number(deployment, &["status", "collisionCount"]);
    let hash = format!(
        "{:010x}",
        hash(format!("{template}{collisions}").as_bytes()) >> 24
    );
    let set_name = format!("{}-{hash}", name(deployment));
    template["metadata"]["labels"][HASH_LABEL] = hash.as_str().into();
    let mut selector = at(deployment, &["spec", "selector"]).clone();
    selector["matchLabels"][HASH_LABEL] = hash.into();
    let mut annotations = at(deployment, &["metadata", "annotations"]).clone();
    if let Some(annotations) = annotations.as_object_mut() {
        annotations.remove(LAST_APPLIED);
    }
    annotations[REVISION] = revision.to_string().into();
    let set = json!({
        "metadata": {
            "name": set_name,
            "labels": template["metadata"]["labels"],
            "annotations": annotations,
            "ownerReferences": [owner_reference(deployment)],
        },
        "spec": {
            "replicas": 0,
            "minReadySeconds": number(deployment, &["spec", "minReadySeconds"]),
            "selector": selector,
            "template": template,
        },
    });
    let scope = scope_of(&REPLICA_SETS, deployment);
    match pass.registry.create(&scope, set, FieldValidation::Ignore) {
        Ok(written) => Ok(written.object),
        Err(error) => {
            if error.reason == "AlreadyExists" {
                let patch = json!({"status": {"collisionCount": collisions + 1}});
                pass.patch(&DEPLOYMENTS, deployment, Part::Status, patch)?;
            } else {
                let message = format!(
                    "Failed to create new replica set {set_name:?}: {}",
                    error.message
                );
                let (kind, reason) = (EventKind::Warning, "ReplicaSetCreateError");
                record(pass.registry, deployment, COMPONENT, kind, reason, &message);
            }
            Err(error)
        }
    }
}

fn is_rolling_out(old: &[Value]) -> bool {
    old.iter()
        .any(|set| replicas(set) > 0 || number(set, &["status", "replicas"]) > 0)
}

fn scale(pass: &Pass, deployment: &Value, set: &mut Value, wanted: i64) -> Result<(), ApiError> {
    let current = replicas(set);
    if current == wanted {
        return Ok(());
    }
    let patch = json!({"spec": {"replicas": wanted}});
    *set = pass.patch(&REPLICA_SETS, set, Part::Main, patch)?;
    let direction = if wanted > current { "up" } else { "down" };
    let message = format!(
        "Scaled {direction} replica set {} from {current} to {wanted}",
        name(set)
    );
    let kind = EventKind::Normal;
    record(
        pass.registry,
        deployment,
        COMPONENT,
        kind,
        "ScalingReplicaSet",
        &message,
    );
    Ok(())
}

/// Give all replicas to the latest version in use. Other versions keep what they have.
fn scale_directly(
    pass: &Pass,
    deployment: &Value,
    new: Option<&mut Value>,
    old: &mut [Value],
) -> Result<(), ApiError> {
    let others: i64;
    let target = match new {
        Some(new) if replicas(new) > 0 || !is_rolling_out(old) => {
            others = old.iter().map(replicas).sum();
            Some(new)
        }
        _ => {
            let position = old.iter().rposition(|set| replicas(set) > 0);
            let total: i64 = old.iter().map(replicas).sum();
            others = total - position.map_or(0, |position| replicas(&old[position]));
            position.map(|position| &mut old[position])
        }
    };
    match target {
        Some(set) => scale(
            pass,
            deployment,
            set,
            (replicas(deployment) - others).max(0),
        ),
        None => Ok(()),
    }
}

/// Stop all old Pods before starting new ones.
fn recreate(
    pass: &Pass,
    deployment: &Value,
    new: Option<&mut Value>,
    old: &mut [Value],
) -> Result<(), ApiError> {
    for set in old.iter_mut() {
        scale(pass, deployment, set, 0)?;
    }
    // Pods that are shutting down no longer count for their ReplicaSet, but still run.
    let still_runs = pass.list(&PODS)?.iter().any(|pod| {
        controller_uid(pod).is_some_and(|owner| old.iter().any(|set| uid(set) == owner))
            && !["Succeeded", "Failed"].contains(&text(pod, &["status", "phase"]))
    });
    match new {
        Some(new) if !still_runs => scale(pass, deployment, new, replicas(deployment)),
        _ => Ok(()),
    }
}

/// Move replicas while enough Pods are available and not too many exist.
fn roll(
    pass: &Pass,
    deployment: &Value,
    new: Option<&mut Value>,
    old: &mut [Value],
) -> Result<(), ApiError> {
    let Some(new) = new else {
        return Ok(());
    };
    let wanted = replicas(deployment);
    let (max_surge, max_unavailable) = limits(deployment);
    let old_total: i64 = old.iter().map(replicas).sum();

    let current = replicas(new);
    if current > wanted {
        scale(pass, deployment, new, wanted)?;
    } else {
        let room = (wanted + max_surge - old_total - current).max(0);
        scale(pass, deployment, new, (current + room).min(wanted))?;
    }

    let available = |set: &Value| number(set, &["status", "availableReplicas"]);
    // New Pods that are not available yet count as unavailable, too.
    let new_unavailable = (replicas(new) - available(new)).max(0);
    let minimum = wanted - max_unavailable;
    let mut removable = old_total + replicas(new) - minimum - new_unavailable;
    // Pods that do not work can go first. This does not make anything less available.
    for set in old.iter_mut() {
        let broken = (replicas(set) - available(set)).clamp(0, removable.max(0));
        scale(pass, deployment, set, replicas(set) - broken)?;
        removable -= broken;
    }
    let all_available = available(new) + old.iter().map(available).sum::<i64>();
    let mut removable = removable.min(all_available - minimum).max(0);
    for set in old.iter_mut() {
        let count = replicas(set).min(removable);
        scale(pass, deployment, set, replicas(set) - count)?;
        removable -= count;
    }
    Ok(())
}

/// How many Pods may exist in addition, and how many may be missing.
fn limits(deployment: &Value) -> (i64, i64) {
    let limit = |key: &str, round_up| {
        let value = at(deployment, &["spec", "strategy", "rollingUpdate", key]);
        share(value, replicas(deployment), round_up).unwrap_or(0)
    };
    let max_surge = limit("maxSurge", true);
    let max_unavailable = limit("maxUnavailable", false).min(replicas(deployment));
    // Otherwise the rollout could never start.
    if max_surge == 0 && max_unavailable == 0 {
        (0, 1)
    } else {
        (max_surge, max_unavailable)
    }
}

fn update_status(
    pass: &mut Pass,
    deployment: &Value,
    new: Option<&Value>,
    old: &[Value],
) -> Result<(), ApiError> {
    let sum = |key: &str| -> i64 {
        let sets = old.iter().chain(new);
        sets.map(|set| number(set, &["status", key])).sum()
    };
    let total = sum("replicas");
    let ready = sum("readyReplicas");
    let available = sum("availableReplicas");
    let updated = new.map_or(0, |set| number(set, &["status", "replicas"]));
    let wanted = replicas(deployment);

    let has_minimum = available >= wanted - limits(deployment).1;
    let availability = if has_minimum {
        (
            "True",
            "MinimumReplicasAvailable",
            "Deployment has minimum availability.".to_owned(),
        )
    } else {
        (
            "False",
            "MinimumReplicasUnavailable",
            "Deployment does not have minimum availability.".to_owned(),
        )
    };
    let mut conditions = vec![new_condition(deployment, "Available", availability, false)];

    if let Some(set) = new {
        let status = |key: &str| number(deployment, &["status", key]);
        let is_complete = updated == wanted && total == wanted && available == wanted;
        let old_before = status("replicas") - status("updatedReplicas");
        let has_progress = updated > status("updatedReplicas")
            || total - updated < old_before
            || ready > status("readyReplicas")
            || available > status("availableReplicas");
        let previous = condition(deployment, "Progressing");
        let reason = previous.map_or("", |condition| text(condition, &["reason"]));
        let is_current = number(deployment, &["status", "observedGeneration"])
            == number(deployment, &["metadata", "generation"]);
        let state = if is_complete {
            let message = format!("ReplicaSet {:?} has successfully progressed.", name(set));
            ("True", "NewReplicaSetAvailable", message)
        } else {
            let message = format!("ReplicaSet {:?} is progressing.", name(set));
            ("True", "ReplicaSetUpdated", message)
        };
        let deadline = number(deployment, &["spec", "progressDeadlineSeconds"]);
        let last = previous
            .and_then(|condition| parse_timestamp(text(condition, &["lastUpdateTime"])))
            .filter(|_| is_current && !has_progress && !is_complete)
            .map(|last| last + Duration::seconds(deadline));
        let state = match last {
            // Once a version is complete, a missing Pod is not a problem of the rollout.
            _ if reason == "NewReplicaSetAvailable" && is_current => {
                let message = format!("ReplicaSet {:?} has successfully progressed.", name(set));
                ("True", "NewReplicaSetAvailable", message)
            }
            Some(end) if end <= pass.now || reason == "ProgressDeadlineExceeded" => {
                let message = format!("ReplicaSet {:?} has timed out progressing.", name(set));
                ("False", "ProgressDeadlineExceeded", message)
            }
            Some(end) => {
                pass.wake_at(end);
                state
            }
            None => state,
        };
        conditions.push(new_condition(
            deployment,
            "Progressing",
            state,
            has_progress,
        ));
    } else if let Some(previous) = condition(deployment, "Progressing") {
        conditions.push(previous.clone());
    }

    let status = json!({
        "observedGeneration": deployment["metadata"]["generation"],
        "replicas": total,
        "updatedReplicas": updated,
        "readyReplicas": ready,
        "availableReplicas": available,
        "unavailableReplicas": (total.max(wanted) - available).max(0),
        "conditions": conditions,
    });
    pass.patch(
        &DEPLOYMENTS,
        deployment,
        Part::Status,
        json!({"status": status}),
    )?;
    Ok(())
}

/// Build a condition. The times only change if the content does, or if `is_update` is set.
fn new_condition(
    deployment: &Value,
    kind: &str,
    (status, reason, message): (&str, &str, String),
    is_update: bool,
) -> Value {
    let now = now_timestamp();
    let previous = condition(deployment, kind);
    let transition = previous
        .filter(|previous| previous["status"] == status)
        .map_or(json!(now), |previous| {
            previous["lastTransitionTime"].clone()
        });
    let update = previous
        .filter(|previous| {
            !is_update && previous["reason"] == reason && previous["message"] == message
        })
        .map_or(json!(now), |previous| previous["lastUpdateTime"].clone());
    json!({
        "type": kind,
        "status": status,
        "reason": reason,
        "message": message,
        "lastTransitionTime": transition,
        "lastUpdateTime": update,
    })
}

/// Keep a limited number of old versions for rollbacks.
fn remove_old_sets(pass: &Pass, deployment: &Value, old: &[Value]) -> Result<(), ApiError> {
    let limit = number(deployment, &["spec", "revisionHistoryLimit"]);
    let unused: Vec<_> = old
        .iter()
        .filter(|set| replicas(set) == 0 && number(set, &["status", "replicas"]) == 0)
        .collect();
    let excess = unused
        .len()
        .saturating_sub(usize::try_from(limit).unwrap_or(0));
    for set in unused.into_iter().take(excess) {
        let options = DeleteOptions {
            uid: Some(uid(set).to_owned()),
            ..DeleteOptions::default()
        };
        pass.registry
            .delete(&scope_of(&REPLICA_SETS, set), name(set), &options)?;
    }
    Ok(())
}
