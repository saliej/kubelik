//! What the controllers that own Pods have in common.

use std::cmp::Reverse;

use serde_json::{Value, json};

use super::{EventKind, Pass, is_ready, owner_reference, record, scope_of, uid};
use crate::api::document::{is_deleting, name, text};
use crate::api::{ApiError, DeleteOptions, FieldValidation, PODS};

/// Limits the work of one pass. The next pass continues.
pub(super) const BATCH: usize = 50;

/// Whether a Pod ran to its end.
pub(super) fn is_finished(pod: &Value) -> bool {
    ["Succeeded", "Failed"].contains(&text(pod, &["status", "phase"]))
}

/// Whether a Pod still runs or is going to.
pub(super) fn is_active(pod: &Value) -> bool {
    !is_deleting(pod) && !is_finished(pod)
}

/// Sorts the least useful Pods to the front.
pub(super) fn usefulness(pod: &Value) -> impl Ord + use<'_> {
    (
        !text(pod, &["spec", "nodeName"]).is_empty(),
        text(pod, &["status", "phase"]) == "Running",
        is_ready(pod),
        Reverse(text(pod, &["metadata", "creationTimestamp"])),
    )
}

/// Build a Pod from the template of its owner.
pub(super) fn from_template(owner: &Value) -> Value {
    let template = &owner["spec"]["template"];
    // Leaves room for the random part of the name.
    let prefix: String = name(owner).chars().take(200).collect();
    json!({
        "metadata": {
            "generateName": format!("{prefix}-"),
            "labels": template["metadata"]["labels"],
            "annotations": template["metadata"]["annotations"],
            "finalizers": template["metadata"]["finalizers"],
            "ownerReferences": [owner_reference(owner)],
        },
        "spec": template["spec"],
    })
}

pub(super) fn create(
    pass: &Pass,
    owner: &Value,
    component: &str,
    pod: Value,
) -> Result<(), ApiError> {
    let scope = scope_of(&PODS, owner);
    let result = pass.registry.create(&scope, pod, FieldValidation::Ignore);
    let (kind, reason, message) = match &result {
        Ok(written) => {
            let message = format!("Created pod: {}", name(&written.object));
            (EventKind::Normal, "SuccessfulCreate", message)
        }
        Err(error) => {
            let message = format!("Error creating: {}", error.message);
            (EventKind::Warning, "FailedCreate", message)
        }
    };
    record(pass.registry, owner, component, kind, reason, &message);
    result.map(|_| ())
}

pub(super) fn delete(
    pass: &Pass,
    owner: &Value,
    component: &str,
    pod: &Value,
) -> Result<(), ApiError> {
    let options = DeleteOptions {
        uid: Some(uid(pod).to_owned()),
        ..DeleteOptions::default()
    };
    let scope = scope_of(&PODS, pod);
    pass.registry.delete(&scope, name(pod), &options)?;
    let message = format!("Deleted pod: {}", name(pod));
    let kind = EventKind::Normal;
    record(
        pass.registry,
        owner,
        component,
        kind,
        "SuccessfulDelete",
        &message,
    );
    Ok(())
}
