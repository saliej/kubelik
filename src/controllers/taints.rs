//! Deletes Pods that do not tolerate a taint with the effect `NoExecute` of their node.

use std::collections::HashMap;

use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use super::{EventKind, Pass, is_tolerated, record, scope_of, tolerates, uid};
use crate::api::document::{at, is_deleting, items, name, now_timestamp, parse_timestamp, text};
use crate::api::{ApiError, DeleteOptions, FieldValidation, NODES, PODS, Part, PatchType};

const COMPONENT: &str = "taint-eviction-controller";

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    let nodes = pass.list(&NODES)?;
    let taints: HashMap<&str, Vec<&Value>> = nodes
        .iter()
        .map(|node| {
            let taints = items(at(node, &["spec", "taints"])).iter();
            let taints = taints.filter(|taint| taint["effect"] == "NoExecute");
            (name(node), taints.collect())
        })
        .filter(|(_, taints): &(_, Vec<_>)| !taints.is_empty())
        .collect();
    if taints.is_empty() {
        return Ok(());
    }
    for pod in pass.list(&PODS)?.iter().filter(|pod| !is_deleting(pod)) {
        let Some(taints) = taints.get(text(pod, &["spec", "nodeName"])) else {
            continue;
        };
        let Some(end) = end(pod, taints) else {
            continue;
        };
        if end > pass.now {
            pass.wake_at(end);
        } else {
            let result = evict(pass, pod);
            pass.check(pod, result);
        }
    }
    Ok(())
}

/// When a Pod has to leave. `None` if it can stay.
fn end(pod: &Value, taints: &[&Value]) -> Option<OffsetDateTime> {
    if !taints.iter().all(|taint| is_tolerated(pod, taint)) {
        return Some(OffsetDateTime::UNIX_EPOCH);
    }
    let limits = items(at(pod, &["spec", "tolerations"])).iter();
    let limits =
        limits.filter(|toleration| taints.iter().any(|taint| tolerates(toleration, taint)));
    let limit = limits
        .filter_map(|toleration| toleration["tolerationSeconds"].as_i64())
        .min()?;
    // The time begins when both the taint and the Pod are there.
    let time = |value: &Value| value.as_str().and_then(parse_timestamp);
    let added = taints.iter().filter_map(|taint| time(&taint["timeAdded"]));
    let start = added
        .chain(time(at(pod, &["metadata", "creationTimestamp"])))
        .max()?;
    Some(start.saturating_add(Duration::seconds(limit.max(0))))
}

fn evict(pass: &Pass, pod: &Value) -> Result<(), ApiError> {
    let scope = scope_of(&PODS, pod);
    let condition = json!({
        "metadata": {"uid": uid(pod)},
        "status": {"conditions": [{
            "type": "DisruptionTarget",
            "observedGeneration": pod["metadata"]["generation"],
            "status": "True",
            "reason": "DeletionByTaintManager",
            "message": "Taint manager: deleting due to NoExecute taint",
            "lastTransitionTime": now_timestamp(),
        }]},
    });
    pass.registry.patch(
        &scope,
        name(pod),
        Part::Status,
        PatchType::Strategic,
        &condition,
        FieldValidation::Ignore,
    )?;
    let message = format!(
        "Marking for deletion Pod {}/{}",
        super::namespace(pod),
        name(pod)
    );
    let kind = EventKind::Normal;
    record(
        pass.registry,
        pod,
        COMPONENT,
        kind,
        "TaintManagerEviction",
        &message,
    );
    let options = DeleteOptions {
        uid: Some(uid(pod).to_owned()),
        ..DeleteOptions::default()
    };
    pass.registry.delete(&scope, name(pod), &options)?;
    Ok(())
}
