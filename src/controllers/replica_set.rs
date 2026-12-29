//! Keeps the wanted number of Pods for each ReplicaSet.

use serde_json::{Value, json};

use super::pods::{self, BATCH, is_active};
use super::{
    Pass, available_at, controller_uid, is_ready, namespace, number, owner_reference, uid,
};
use crate::api::document::{at, is_deleting, items, now_timestamp};
use crate::api::{ApiError, PODS, Part, REPLICA_SETS, matches_labels};

const COMPONENT: &str = "replicaset-controller";

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    let sets = pass.list(&REPLICA_SETS)?;
    let all = pass.list(&PODS)?;
    for set in sets.iter().filter(|set| !is_deleting(set)) {
        let result = reconcile_one(pass, set, &all);
        pass.check(set, result);
    }
    Ok(())
}

fn reconcile_one(pass: &mut Pass, set: &Value, all: &[Value]) -> Result<(), ApiError> {
    let selector = at(set, &["spec", "selector"]);
    let mut own = Vec::new();
    for pod in all.iter().filter(|pod| namespace(pod) == namespace(set)) {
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
                let references: Vec<_> = references.chain([&reference]).collect();
                let patch = json!({"metadata": {"ownerReferences": references}});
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
            let pod = pods::from_template(set);
            if let Err(error) = pods::create(pass, set, COMPONENT, pod) {
                failure = Some(error);
                break;
            }
        }
    } else if own.len() > wanted {
        // The first ones are the least useful.
        let mut candidates = own.clone();
        candidates.sort_by_key(|pod| pods::usefulness(pod));
        for pod in candidates.iter().take((own.len() - wanted).min(BATCH)) {
            pods::delete(pass, set, COMPONENT, pod)?;
        }
    }
    update_status(pass, set, &own, failure.as_ref())?;
    failure.map_or(Ok(()), Err)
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
