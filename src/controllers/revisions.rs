//! Versions of Pod templates, which StatefulSets and DaemonSets keep as ControllerRevisions.

use serde_json::{Value, json};

use super::recorder::hash;
use super::{Pass, controller_uid, namespace, number, owner_reference, scope_of, uid};
use crate::api::document::{at, is_deleting, items, name, text};
use crate::api::{
    ApiError, CONTROLLER_REVISIONS, DeleteOptions, FieldValidation, Part, Resource, matches_labels,
};

/// On Pods, this names the version of the template that they were created from.
pub(super) const HASH_LABEL: &str = "controller-revision-hash";

/// Ten hexadecimal digits, to tell versions of an object apart.
pub(crate) fn short_hash(text: &str) -> String {
    format!("{:010x}", hash(text.as_bytes()) >> 24)
}

/// The versions of an object, from the oldest to the latest. Takes over those without an owner, so
/// that Pods that were left behind on purpose still have a known version.
pub(super) fn claim(pass: &Pass, owner: &Value, all: &[Value]) -> Result<Vec<Value>, ApiError> {
    let selector = at(owner, &["spec", "selector"]);
    let mut own = Vec::new();
    for revision in all.iter().filter(|revision| !is_deleting(revision)) {
        match controller_uid(revision) {
            Some(controller) if controller == uid(owner) => own.push(revision.clone()),
            None if namespace(revision) == namespace(owner)
                && matches_labels(selector, at(revision, &["metadata", "labels"]))
                    .unwrap_or(false) =>
            {
                let mut owners = items(at(revision, &["metadata", "ownerReferences"])).to_vec();
                owners.retain(|entry| entry["uid"] != uid(owner));
                owners.push(owner_reference(owner));
                let patch = json!({"metadata": {"ownerReferences": owners}});
                own.push(pass.patch(&CONTROLLER_REVISIONS, revision, Part::Main, patch)?);
            }
            _ => {}
        }
    }
    own.sort_by_key(|revision| number(revision, &["revision"]));
    Ok(own)
}

/// Make the version with the present template of `owner` the latest one.
pub(super) fn update(
    pass: &Pass,
    resource: &'static Resource,
    owner: &Value,
    own: &mut Vec<Value>,
) -> Result<Value, ApiError> {
    // This is a strategic merge patch, with which kubectl returns to an earlier version.
    let mut template = at(owner, &["spec", "template"]).clone();
    template["$patch"] = "replace".into();
    let data = json!({"spec": {"template": template}});

    let last = own.last().map_or(0, |last| number(last, &["revision"]));
    let next = last.saturating_add(1);
    if let Some(position) = own.iter().position(|revision| revision["data"] == data) {
        let mut revision = own.remove(position);
        if position < own.len() {
            let patch = json!({"revision": next});
            revision = pass.patch(&CONTROLLER_REVISIONS, &revision, Part::Main, patch)?;
        }
        own.push(revision.clone());
        return Ok(revision);
    }

    // Different templates can have the same hash. The count makes the next attempt differ.
    let collisions = number(owner, &["status", "collisionCount"]);
    let hash = short_hash(&format!("{data}{collisions}"));
    let mut labels = at(owner, &["spec", "template", "metadata", "labels"]).clone();
    labels[HASH_LABEL] = hash.as_str().into();
    let document = json!({
        "metadata": {
            "name": format!("{}-{hash}", name(owner)),
            "labels": labels,
            "ownerReferences": [owner_reference(owner)],
        },
        "data": data,
        "revision": next,
    });
    let scope = scope_of(&CONTROLLER_REVISIONS, owner);
    let created = pass
        .registry
        .create(&scope, document, FieldValidation::Ignore);
    if let Err(error) = &created
        && error.reason == "AlreadyExists"
    {
        let patch = json!({"status": {"collisionCount": collisions + 1}});
        pass.patch(resource, owner, Part::Status, patch)?;
    }
    let revision = created?.object;
    own.push(revision.clone());
    Ok(revision)
}

/// The Pod template of a version.
pub(super) fn template(revision: &Value) -> Value {
    let mut template = at(revision, &["data", "spec", "template"]).clone();
    if let Some(fields) = template.as_object_mut() {
        fields.remove("$patch");
    }
    template
}

/// Whether a Pod was created from a version.
pub(super) fn has_version(pod: &Value, version: &str) -> bool {
    text(pod, &["metadata", "labels", HASH_LABEL]) == version
}

/// Keep a limited number of versions for rollbacks, besides those that are in use.
pub(super) fn remove_old(
    pass: &Pass,
    owner: &Value,
    own: &[Value],
    is_used: impl Fn(&Value) -> bool,
) -> Result<(), ApiError> {
    let limit = number(owner, &["spec", "revisionHistoryLimit"]);
    let unused: Vec<_> = own.iter().filter(|revision| !is_used(revision)).collect();
    let excess = unused
        .len()
        .saturating_sub(usize::try_from(limit).unwrap_or(0));
    for revision in unused.into_iter().take(excess) {
        let options = DeleteOptions {
            uid: Some(uid(revision).to_owned()),
            ..DeleteOptions::default()
        };
        let scope = scope_of(&CONTROLLER_REVISIONS, revision);
        pass.registry.delete(&scope, name(revision), &options)?;
    }
    Ok(())
}
