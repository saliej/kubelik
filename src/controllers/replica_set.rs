//! Keeps the wanted number of Pods for each ReplicaSet and ReplicationController.

use serde_json::{Value, json};

use super::pods::{self, BATCH, is_active};
use super::{Pass, is_available, is_ready, number};
use crate::api::document::{at, is_deleting, now_timestamp};
use crate::api::{ApiError, PODS, Part, REPLICA_SETS, REPLICATION_CONTROLLERS, Resource};

/// The types with their names in events.
const TYPES: [(&Resource, &str); 2] = [
    (&REPLICA_SETS, "replicaset-controller"),
    (&REPLICATION_CONTROLLERS, "replication-controller"),
];

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    for (resource, component) in TYPES {
        let sets = pass.list(resource)?;
        if sets.is_empty() {
            continue;
        }
        let all = pass.list(&PODS)?;
        for set in sets.iter().filter(|set| !is_deleting(set)) {
            let result = reconcile_one(pass, resource, component, set, &all);
            pass.check(set, result);
        }
    }
    Ok(())
}

fn reconcile_one(
    pass: &mut Pass,
    resource: &'static Resource,
    component: &str,
    set: &Value,
    all: &[Value],
) -> Result<(), ApiError> {
    let mut own = pods::claim(pass, set, all, |_| true)?;
    own.retain(|pod| is_active(pod));

    let wanted = usize::try_from(number(set, &["spec", "replicas"])).unwrap_or(0);
    let mut failure = None;
    if own.len() < wanted {
        for _ in 0..(wanted - own.len()).min(BATCH) {
            let pod = pods::from_template(set);
            if let Err(error) = pods::create(pass, set, component, pod) {
                // The set disappears after its Pods.
                failure = Some(error).filter(|error| !error.is_namespace_terminating());
                break;
            }
        }
    } else if own.len() > wanted {
        // The first ones are the least useful.
        let mut candidates = own.clone();
        candidates.sort_by_key(|pod| pods::usefulness(pod));
        for pod in candidates.iter().take((own.len() - wanted).min(BATCH)) {
            pods::delete(pass, set, component, pod)?;
        }
    }
    update_status(pass, resource, set, &own, failure.as_ref())?;
    failure.map_or(Ok(()), Err)
}

/// Report the Pods that existed at the start of the pass. New ones cause another pass.
fn update_status(
    pass: &mut Pass,
    resource: &'static Resource,
    set: &Value,
    pods: &[&Value],
    failure: Option<&ApiError>,
) -> Result<(), ApiError> {
    let min_ready = number(set, &["spec", "minReadySeconds"]);
    let available = pods.iter();
    let available = available.filter(|pod| is_available(pass, pod, min_ready));
    let available = available.count();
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
    pass.patch(resource, set, Part::Status, json!({"status": status}))?;
    Ok(())
}
