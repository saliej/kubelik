//! Deletion of objects whose owners are gone.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::{Pass, namespace, scope_of, uid};
use crate::api::document::{at, is_deleting, items, name, text};
use crate::api::{
    ApiError, DeleteOptions, EVENTS, FOREGROUND_FINALIZER, ORPHAN_FINALIZER, Part, Propagation,
    Resource, Scope,
};

pub(super) fn collect(pass: &mut Pass) -> Result<(), ApiError> {
    let mut objects = Vec::new();
    for resource in pass.registry.types().stored() {
        // There can be many events, and they have no owners.
        if !resource.is(&EVENTS) {
            let list = pass.registry.list_stored(resource)?;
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
    let ancestors = Ancestors::new(&dependents);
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
            let result = finalize(
                pass,
                resource,
                object,
                &own,
                &ancestors,
                has(ORPHAN_FINALIZER),
            );
            pass.check(object, result);
        }
    }
    Ok(())
}

/// Who owns whom, directly.
struct Ancestors<'a>(HashMap<&'a str, Vec<&'a str>>);

impl<'a> Ancestors<'a> {
    fn new(dependents: &[&'a (&'static Resource, Value)]) -> Self {
        let owners = dependents.iter().map(|(_, object)| {
            let owners = owners(object).iter().map(|owner| text(owner, &["uid"]));
            (uid(object), owners.collect())
        });
        Self(owners.collect())
    }

    /// Whether `other` owns an object, or one of its owners, and so on.
    fn contains(&self, object: &'a Value, other: &Value) -> bool {
        let mut seen = HashSet::new();
        let mut open = vec![uid(object)];
        while let Some(next) = open.pop() {
            for owner in self.0.get(next).into_iter().flatten() {
                if *owner == uid(other) {
                    return true;
                }
                if seen.insert(*owner) {
                    open.push(owner);
                }
            }
        }
        false
    }
}

/// Whether an owner has to wait until a dependent is gone.
fn blocks(dependent: &Value, owner: &Value) -> bool {
    let mut references = owners(dependent).iter();
    references.any(|entry| entry["uid"] == uid(owner) && entry["blockOwnerDeletion"] == true)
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
    let types = pass.registry.types();
    let api_version = text(owner, &["apiVersion"]);
    let (group, version) = api_version.split_once('/').unwrap_or(("", api_version));
    if types.remote(group, version).is_some() {
        // Another server has it, even if there is a type with the same name here.
        return Ok(true);
    }
    let kind = text(owner, &["kind"]);
    let Some(resource) = types.find_kind(api_version, kind) else {
        // If nothing is known about this type, deleting the object could be wrong.
        return Ok(!pass.registry.has_ended(group, kind));
    };
    if resource.namespaced && namespace(object).is_empty() {
        // This reference is not valid, because it does not say where the owner is.
        return Ok(true);
    }
    let scope = Scope {
        resource,
        namespace: resource.namespaced.then(|| namespace(object).to_owned()),
    };
    let found = pass.registry.stored_uid(&scope, text(owner, &["name"]))?;
    Ok(found.is_some_and(|found| found == text(owner, &["uid"])))
}

/// Change a list in the metadata of an object. Fails if somebody else changed the object.
fn replace(
    pass: &Pass,
    resource: &'static Resource,
    object: &Value,
    key: &str,
    list: &[&Value],
) -> Result<(), ApiError> {
    if resource.is_custom() {
        // The webhook that converts them might not work.
        let scope = scope_of(resource, object);
        return pass
            .registry
            .change_stored(&scope, object, key, json!(list));
    }
    let version = &object["metadata"]["resourceVersion"];
    let patch = json!({"metadata": {key: list, "resourceVersion": version}});
    pass.patch(resource, object, Part::Main, patch)?;
    Ok(())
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
    ancestors: &Ancestors,
    orphan: bool,
) -> Result<(), ApiError> {
    let mut is_done = true;
    for (dependent_resource, dependent) in dependents.iter().copied() {
        if orphan || has_other_owner(pass, dependent, object)? {
            let others = owners(dependent).iter();
            let others: Vec<_> = others.filter(|owner| owner["uid"] != uid(object)).collect();
            replace(
                pass,
                dependent_resource,
                dependent,
                "ownerReferences",
                &others,
            )?;
        } else {
            // Objects that own each other would wait for each other forever.
            let is_circle = is_deleting(dependent) && ancestors.contains(object, dependent);
            is_done &= is_circle || !blocks(dependent, object);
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
        replace(pass, resource, object, "finalizers", &others)?;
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
