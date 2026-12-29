//! What the controllers that own Pods have in common.

use std::cmp::Reverse;

use serde_json::{Value, json};

use super::{
    EventKind, Pass, controller_uid, is_ready, namespace, owner_reference, record, scope_of, uid,
};
use crate::api::document::{at, is_deleting, items, name, text};
use crate::api::{
    ApiError, DeleteOptions, FieldValidation, PODS, Part, matches_labels, selector_of,
};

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

/// Find the Pods of an owner by its selector. Takes over fitting Pods without an owner if
/// `is_welcome` agrees, and lets Pods go whose labels do not match any more.
pub(super) fn claim<'a>(
    pass: &Pass,
    owner: &Value,
    all: &'a [Value],
    is_welcome: impl Fn(&Value) -> bool,
) -> Result<Vec<&'a Value>, ApiError> {
    let selector = selector_of(owner);
    let mut own = Vec::new();
    for pod in all.iter().filter(|pod| namespace(pod) == namespace(owner)) {
        let matches = matches_labels(&selector, at(pod, &["metadata", "labels"])).unwrap_or(false);
        let references = items(at(pod, &["metadata", "ownerReferences"])).iter();
        match controller_uid(pod) {
            Some(controller) if controller == uid(owner) && matches => own.push(pod),
            // The labels changed, for example to take a Pod out for debugging.
            Some(controller) if controller == uid(owner) => {
                let others: Vec<_> = references
                    .filter(|entry| entry["uid"] != controller)
                    .collect();
                let patch = json!({"metadata": {"ownerReferences": others}});
                pass.patch(&PODS, pod, Part::Main, patch)?;
            }
            None if matches && is_active(pod) && is_welcome(pod) => {
                let reference = owner_reference(owner);
                let references: Vec<_> = references.chain([&reference]).collect();
                let patch = json!({"metadata": {"ownerReferences": references}});
                pass.patch(&PODS, pod, Part::Main, patch)?;
                own.push(pod);
            }
            _ => {}
        }
    }
    Ok(own)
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
    if matches!(&result, Err(error) if error.is_namespace_terminating()) {
        return result.map(drop);
    }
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
