//! Keeps the wanted number of Pods for each ReplicaSet.

use std::cmp::Reverse;

use serde_json::{Value, json};

use super::{
    EventKind, Pass, available_at, controller_uid, is_ready, namespace, number, owner_reference,
    record, scope_of, uid,
};
use crate::api::document::{at, is_deleting, items, name, now_timestamp, text};
use crate::api::{
    ApiError, DeleteOptions, FieldValidation, PODS, Part, REPLICA_SETS, matches_labels,
};

const COMPONENT: &str = "replicaset-controller";
/// Limits the work of one pass. The next pass continues.
const BATCH: usize = 50;

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    let sets = pass.list(&REPLICA_SETS)?;
    let pods = pass.list(&PODS)?;
    for set in sets.iter().filter(|set| !is_deleting(set)) {
        let result = reconcile_one(pass, set, &pods);
        pass.check(set, result);
    }
    Ok(())
}

/// Whether a Pod still runs or is going to.
pub(super) fn is_active(pod: &Value) -> bool {
    !is_deleting(pod) && !["Succeeded", "Failed"].contains(&text(pod, &["status", "phase"]))
}

fn reconcile_one(pass: &mut Pass, set: &Value, pods: &[Value]) -> Result<(), ApiError> {
    let selector = at(set, &["spec", "selector"]);
    let mut own = Vec::new();
    for pod in pods.iter().filter(|pod| namespace(pod) == namespace(set)) {
        let matches = matches_labels(selector, at(pod, &["metadata", "labels"])).unwrap_or(false);
        match controller_uid(pod) {
            Some(owner) if owner == uid(set) && matches => own.push(pod),
            // The labels changed, for example to take a Pod out for debugging.
            Some(owner) if owner == uid(set) => {
                let references = items(at(pod, &["metadata", "ownerReferences"])).iter();
                let others: Vec<_> = references.filter(|entry| entry["uid"] != owner).collect();
                let patch = json!({"metadata": {"ownerReferences": others}});
                pass.patch(&PODS, pod, Part::Main, patch)?;
            }
            None if matches && is_active(pod) => {
                let references = items(at(pod, &["metadata", "ownerReferences"])).iter();
                let reference = owner_reference(set);
                let all: Vec<_> = references.chain([&reference]).collect();
                let patch = json!({"metadata": {"ownerReferences": all}});
                pass.patch(&PODS, pod, Part::Main, patch)?;
                own.push(pod);
            }
            _ => {}
        }
    }
    own.retain(|pod| is_active(pod));

    let wanted = usize::try_from(number(set, &["spec", "replicas"])).unwrap_or(0);
    let mut failure = None;
    if own.len() < wanted {
        for _ in 0..(wanted - own.len()).min(BATCH) {
            if let Err(error) = create_pod(pass, set) {
                let message = format!("Error creating: {}", error.message);
                let kind = EventKind::Warning;
                record(
                    pass.registry,
                    set,
                    COMPONENT,
                    kind,
                    "FailedCreate",
                    &message,
                );
                failure = Some(error);
                break;
            }
        }
    } else if own.len() > wanted {
        // The first ones are the least useful.
        let mut candidates = own.clone();
        candidates.sort_by_key(|pod| {
            (
                !text(pod, &["spec", "nodeName"]).is_empty(),
                text(pod, &["status", "phase"]) == "Running",
                is_ready(pod),
                Reverse(text(pod, &["metadata", "creationTimestamp"])),
            )
        });
        for pod in candidates.iter().take((own.len() - wanted).min(BATCH)) {
            delete_pod(pass, set, pod)?;
        }
    }
    update_status(pass, set, &own, failure.as_ref())?;
    failure.map_or(Ok(()), Err)
}

fn create_pod(pass: &Pass, set: &Value) -> Result<(), ApiError> {
    let template = at(set, &["spec", "template"]);
    // Leaves room for the random part of the name.
    let prefix: String = name(set).chars().take(200).collect();
    let pod = json!({
        "metadata": {
            "generateName": format!("{prefix}-"),
            "labels": template["metadata"]["labels"],
            "annotations": template["metadata"]["annotations"],
            "finalizers": template["metadata"]["finalizers"],
            "ownerReferences": [owner_reference(set)],
        },
        "spec": template["spec"],
    });
    let written = pass
        .registry
        .create(&scope_of(&PODS, set), pod, FieldValidation::Ignore)?;
    let message = format!("Created pod: {}", name(&written.object));
    let kind = EventKind::Normal;
    record(
        pass.registry,
        set,
        COMPONENT,
        kind,
        "SuccessfulCreate",
        &message,
    );
    Ok(())
}

fn delete_pod(pass: &Pass, set: &Value, pod: &Value) -> Result<(), ApiError> {
    let options = DeleteOptions {
        uid: Some(uid(pod).to_owned()),
        ..DeleteOptions::default()
    };
    pass.registry
        .delete(&scope_of(&PODS, pod), name(pod), &options)?;
    let message = format!("Deleted pod: {}", name(pod));
    let kind = EventKind::Normal;
    record(
        pass.registry,
        set,
        COMPONENT,
        kind,
        "SuccessfulDelete",
        &message,
    );
    Ok(())
}

/// Report the Pods that existed at the start of the pass. New ones cause another pass.
fn update_status(
    pass: &mut Pass,
    set: &Value,
    pods: &[&Value],
    failure: Option<&ApiError>,
) -> Result<(), ApiError> {
    let min_ready = number(set, &["spec", "minReadySeconds"]);
    let mut available = 0;
    for time in pods.iter().filter_map(|pod| available_at(pod, min_ready)) {
        if time <= pass.now {
            available += 1;
        } else {
            pass.wake_at(time);
        }
    }
    let labels = at(set, &["spec", "template", "metadata", "labels"]).as_object();
    let has_all_labels = |pod: &&&Value| {
        let actual = at(pod, &["metadata", "labels"]);
        let mut wanted = labels.into_iter().flatten();
        wanted.all(|(key, value)| actual.get(key) == Some(value))
    };
    let previous = super::condition(set, "ReplicaFailure");
    let conditions = match (failure, previous) {
        (None, _) => json!([]),
        // Keep the time of the first failure.
        (Some(error), Some(previous)) if previous["message"] == error.message => json!([previous]),
        (Some(error), _) => json!([{
            "type": "ReplicaFailure",
            "status": "True",
            "reason": "FailedCreate",
            "message": error.message,
            "lastTransitionTime": now_timestamp(),
        }]),
    };
    let status = json!({
        "replicas": pods.len(),
        "fullyLabeledReplicas": pods.iter().filter(has_all_labels).count(),
        "readyReplicas": pods.iter().filter(|pod| is_ready(pod)).count(),
        "availableReplicas": available,
        "observedGeneration": set["metadata"]["generation"],
        "conditions": conditions,
    });
    pass.patch(&REPLICA_SETS, set, Part::Status, json!({"status": status}))?;
    Ok(())
}
