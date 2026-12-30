//! Calculates how many Pods each PodDisruptionBudget allows to evict.

use std::collections::HashSet;

use serde_json::{Map, Value, json};
use time::Duration;

use super::{Pass, controller_uid, is_ready, number};
use crate::api::document::{at, is_deleting, items, name, now_timestamp, parse_timestamp, text};
use crate::api::{
    ApiError, DEPLOYMENTS, POD_DISRUPTION_BUDGETS, PODS, Part, REPLICA_SETS,
    REPLICATION_CONTROLLERS, STATEFUL_SETS, protects, share,
};

/// How long an evicted Pod counts as gone although it still looks healthy.
const EVICTION_LIMIT: Duration = Duration::minutes(2);

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    let budgets = pass.list(&POD_DISRUPTION_BUDGETS)?;
    if budgets.is_empty() {
        return Ok(());
    }
    let pods = pass.list(&PODS)?;
    let mut owners = Vec::new();
    for resource in [
        &REPLICA_SETS,
        &STATEFUL_SETS,
        &REPLICATION_CONTROLLERS,
        &DEPLOYMENTS,
    ] {
        owners.append(&mut pass.list(resource)?);
    }
    for budget in budgets.iter().filter(|budget| !is_deleting(budget)) {
        let own: Vec<_> = pods.iter().filter(|pod| protects(budget, pod)).collect();
        let result = reconcile_one(pass, budget, &own, &owners);
        pass.check(budget, result);
    }
    Ok(())
}

/// The number of Pods that the owners of these Pods want.
fn wanted(pods: &[&Value], owners: &[Value]) -> i64 {
    let find = |uid: &str| owners.iter().find(|owner| super::uid(owner) == uid);
    let mut seen = HashSet::new();
    let mut total = 0;
    for pod in pods {
        let Some(mut owner) = controller_uid(pod).and_then(find) else {
            continue;
        };
        // During a rollout, only the Deployment knows the number.
        if let Some(deployment) = controller_uid(owner).and_then(find) {
            owner = deployment;
        }
        if seen.insert(super::uid(owner)) {
            total += number(owner, &["spec", "replicas"]);
        }
    }
    total
}

fn reconcile_one(
    pass: &mut Pass,
    budget: &Value,
    pods: &[&Value],
    owners: &[Value],
) -> Result<(), ApiError> {
    let (minimum, maximum) = (
        at(budget, &["spec", "minAvailable"]),
        at(budget, &["spec", "maxUnavailable"]),
    );
    let count = i64::try_from(pods.len()).unwrap_or(i64::MAX);
    let (expected, desired) = if !maximum.is_null() {
        let expected = wanted(pods, owners);
        (
            expected,
            expected - share(maximum, expected, true).unwrap_or(0),
        )
    } else if minimum.is_string() {
        let expected = wanted(pods, owners);
        (expected, share(minimum, expected, true).unwrap_or(0))
    } else {
        (count, minimum.as_i64().unwrap_or(0))
    };
    let desired = desired.max(0);

    let mut disrupted = Map::new();
    let previous = at(budget, &["status", "disruptedPods"]).as_object();
    for (pod_name, time) in previous.into_iter().flatten() {
        let time_of = time.as_str().and_then(parse_timestamp);
        if let Some(end) = time_of.map(|time| time.saturating_add(EVICTION_LIMIT))
            && end > pass.now
            && pods
                .iter()
                .any(|pod| name(pod) == pod_name && !is_deleting(pod))
        {
            pass.wake_at(end);
            disrupted.insert(pod_name.clone(), time.clone());
        }
    }
    let is_healthy =
        |pod: &&&Value| is_ready(pod) && !is_deleting(pod) && !disrupted.contains_key(name(pod));
    let healthy = pods.iter().filter(is_healthy).count();
    let healthy = i64::try_from(healthy).unwrap_or(i64::MAX);
    let allowed = if expected > 0 {
        (healthy - desired).max(0)
    } else {
        0
    };

    let (state, reason) = if allowed > 0 {
        ("True", "SufficientPods")
    } else {
        ("False", "InsufficientPods")
    };
    let generation = &budget["metadata"]["generation"];
    let condition = super::condition(budget, "DisruptionAllowed");
    let since = condition
        .filter(|condition| condition["status"] == state)
        .map(|condition| text(condition, &["lastTransitionTime"]).to_owned());
    let others = items(at(budget, &["status", "conditions"])).iter();
    let others = others.filter(|condition| condition["type"] != "DisruptionAllowed");
    let own = json!({
        "type": "DisruptionAllowed",
        "status": state,
        "reason": reason,
        "message": "",
        "observedGeneration": generation,
        "lastTransitionTime": since.unwrap_or_else(now_timestamp),
    });
    let mut status = json!({
        "observedGeneration": generation,
        "disruptionsAllowed": allowed,
        "currentHealthy": healthy,
        "desiredHealthy": desired,
        "expectedPods": expected,
        "conditions": others.chain([&own]).collect::<Vec<_>>(),
    });
    // Merging does not remove entries that are only missing.
    let old = previous.into_iter().flatten().map(|(name, _)| name);
    let removed = old.filter(|name| !disrupted.contains_key(*name));
    let removed: Vec<_> = removed.cloned().collect();
    for name in removed {
        disrupted.insert(name, Value::Null);
    }
    if !disrupted.is_empty() {
        status["disruptedPods"] = disrupted.into();
    }
    // An eviction at the same time must not be lost.
    let version = &budget["metadata"]["resourceVersion"];
    let patch = json!({"metadata": {"resourceVersion": version}, "status": status});
    pass.patch(&POD_DISRUPTION_BUDGETS, budget, Part::Status, patch)?;
    Ok(())
}
