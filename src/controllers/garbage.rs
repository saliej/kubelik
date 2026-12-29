//! Deletion of objects whose owners are gone.

use serde_json::{Value, json};

use super::{Pass, controller_uid, namespace, scope_of, uid};
use crate::api::document::{at, is_deleting, items, name, text};
use crate::api::{
    ApiError, DeleteOptions, EVENTS, FOREGROUND_FINALIZER, ORPHAN_FINALIZER, Part, Propagation,
    RESOURCES, Resource, Scope,
};

pub(super) fn collect(pass: &mut Pass) -> Result<(), ApiError> {
    let mut objects = Vec::new();
    for resource in RESOURCES {
        // There can be many events, and they have no owners.
        if resource.kind != EVENTS.kind {
            let list = pass.list(resource)?;
            objects.extend(list.into_iter().map(|object| (resource, object)));
        }
    }
    let dependents: Vec<_> = objects
        .iter()
        .filter(|(_, object)| !owners(object).is_empty())
        .collect();
    for (resource, object) in &dependents {
        let result = collect_dependent(pass, resource, object);
        pass.check(object, result);
    }
    for (resource, object) in &objects {
        let finalizers = items(at(object, &["metadata", "finalizers"]));
        let has = |finalizer: &str| finalizers.iter().any(|entry| entry == finalizer);
        if is_deleting(object) && (has(ORPHAN_FINALIZER) || has(FOREGROUND_FINALIZER)) {
            let own: Vec<_> = dependents
                .iter()
                .filter(|(_, dependent)| {
                    // References to other namespaces are not valid.
                    if ![namespace(dependent), ""].contains(&namespace(object)) {
                        return false;
                    }
                    let owners = owners(dependent);
                    owners.iter().any(|owner| owner["uid"] == uid(object))
                })
                .copied()
                .collect();
            let result = finalize(pass, resource, object, &own, has(ORPHAN_FINALIZER));
            pass.check(object, result);
        }
    }
    Ok(())
}

fn owners(object: &Value) -> &[Value] {
    items(at(object, &["metadata", "ownerReferences"]))
}

/// Delete an object if none of its owners exist.
fn collect_dependent(
    pass: &Pass,
    resource: &'static Resource,
    object: &Value,
) -> Result<(), ApiError> {
    if is_deleting(object) {
        return Ok(());
    }
    for owner in owners(object) {
        if exists(pass, object, owner)? {
            return Ok(());
        }
    }
    delete(pass, resource, object, Propagation::Background)
}

/// Look up an owner. This has to use the latest state: an owner can be newer than a list.
fn exists(pass: &Pass, object: &Value, owner: &Value) -> Result<bool, ApiError> {
    let resource = RESOURCES.into_iter().find(|resource| {
        resource.kind == text(owner, &["kind"])
            && resource.api_version() == text(owner, &["apiVersion"])
    });
    let Some(resource) = resource else {
        // Nothing is known about this type. Deleting the object could be wrong.
        return Ok(true);
    };
    if resource.namespaced && namespace(object).is_empty() {
        // This reference is not valid, because it does not say where the owner is.
        return Ok(true);
    }
    let scope = Scope {
        resource,
        namespace: resource.namespaced.then(|| namespace(object).to_owned()),
    };
    match pass.registry.get(&scope, text(owner, &["name"])) {
        Ok(found) => Ok(uid(&found) == text(owner, &["uid"])),
        Err(error) if error.code == 404 => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether an object has an owner that stays, apart from `leaving`.
fn has_other_owner(pass: &Pass, object: &Value, leaving: &Value) -> Result<bool, ApiError> {
    for owner in owners(object) {
        if owner["uid"] != uid(leaving) && exists(pass, object, owner)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Handle the dependents of an object that waits for them, then let the object go.
fn finalize(
    pass: &Pass,
    resource: &'static Resource,
    object: &Value,
    dependents: &[&(&'static Resource, Value)],
    orphan: bool,
) -> Result<(), ApiError> {
    let mut is_done = true;
    for (dependent_resource, dependent) in dependents.iter().copied() {
        if orphan || has_other_owner(pass, dependent, object)? {
            let others = owners(dependent).iter();
            let others: Vec<_> = others.filter(|owner| owner["uid"] != uid(object)).collect();
            let patch = json!({"metadata": {"ownerReferences": others}});
            pass.patch(dependent_resource, dependent, Part::Main, patch)?;
        } else {
            is_done &= controller_uid(dependent) != Some(uid(object));
            if !is_deleting(dependent) {
                delete(pass, dependent_resource, dependent, Propagation::Foreground)?;
            }
        }
    }
    if is_done {
        let finalizers = items(at(object, &["metadata", "finalizers"])).iter();
        let others: Vec<_> = finalizers
            .filter(|entry| *entry != ORPHAN_FINALIZER && *entry != FOREGROUND_FINALIZER)
            .collect();
        let patch = json!({"metadata": {"finalizers": others}});
        pass.patch(resource, object, Part::Main, patch)?;
    }
    Ok(())
}

fn delete(
    pass: &Pass,
    resource: &'static Resource,
    object: &Value,
    propagation: Propagation,
) -> Result<(), ApiError> {
    let options = DeleteOptions {
        uid: Some(uid(object).to_owned()),
        propagation,
        ..DeleteOptions::default()
    };
    pass.registry
        .delete(&scope_of(resource, object), name(object), &options)?;
    Ok(())
}
