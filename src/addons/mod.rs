//! Software that belongs to the cluster, but runs in Pods like that of users.
//!
//! Each add-on is a list of objects. kubelik creates those that are missing, and replaces them if a new
//! version of kubelik has other ones. Until then, users can change them.

mod status;

use serde_json::Value;

use crate::api::document::{at, is_deleting, name, text};
use crate::api::{
    ApiError, DeleteOptions, FieldValidation, Part, PatchType, RESOURCES, Registry, Resource, Scope,
};
use crate::config::AddonsConfig;
use crate::controllers::{EventKind, record_once, short_hash};
pub(crate) use status::{AddonStatus, State, status};

const MANAGED_LABEL: &str = "app.kubernetes.io/managed-by";
const MANAGER: &str = "kubelik";
/// The add-on that an object belongs to.
const ADDON_LABEL: &str = "kubelik.dev/addon";
/// Identifies the version of the object that kubelik wrote.
const VERSION_ANNOTATION: &str = "kubelik.dev/version";

/// An add-on: its name, its objects, and whether the configuration enables it.
type Addon = (&'static str, &'static str, fn(&AddonsConfig) -> bool);

const ADDONS: [Addon; 3] = [
    ("dns", include_str!("dns.json"), |config| config.dns),
    ("ingress", include_str!("ingress.json"), |config| {
        config.ingress
    }),
    ("storage", include_str!("storage.json"), |config| {
        config.storage
    }),
];

/// Make the objects of all add-ons match the configuration. The result has the errors of single
/// objects, which do not stop the others.
pub(crate) fn reconcile(registry: &Registry, config: &AddonsConfig) -> Vec<(Value, ApiError)> {
    let mut errors = Vec::new();
    for (addon, list, is_enabled) in ADDONS {
        for object in objects(addon, list) {
            let result = if is_enabled(config) {
                apply(registry, &object, addon)
            } else {
                remove(registry, &object, addon)
            };
            if let Err(error) = result {
                errors.push((object, error));
            }
        }
    }
    errors
}

/// Read the objects of an add-on, and mark them as its own.
fn objects(addon: &str, list: &str) -> Vec<Value> {
    // A test makes sure that all lists are valid.
    let mut list: Value = serde_json::from_str(list).unwrap_or_default();
    let mut objects = match list["items"].take() {
        Value::Array(objects) => objects,
        _ => Vec::new(),
    };
    for object in &mut objects {
        let version = short_hash(&object.to_string());
        object["metadata"]["labels"][MANAGED_LABEL] = MANAGER.into();
        object["metadata"]["labels"][ADDON_LABEL] = addon.into();
        object["metadata"]["annotations"][VERSION_ANNOTATION] = version.into();
    }
    objects
}

fn scope(object: &Value) -> Option<Scope> {
    let is_same = |resource: &&&'static Resource| {
        object["kind"] == resource.kind && object["apiVersion"] == resource.api_version().as_str()
    };
    let resource = RESOURCES.iter().find(is_same)?;
    let namespace = object["metadata"]["namespace"].as_str();
    Some(Scope {
        resource,
        namespace: namespace.map(str::to_owned),
    })
}

fn find(registry: &Registry, scope: &Scope, name: &str) -> Result<Option<Value>, ApiError> {
    match registry.get(scope, name) {
        Ok(object) => Ok(Some(object)),
        Err(error) if error.code == 404 => Ok(None),
        Err(error) => Err(error),
    }
}

fn apply(registry: &Registry, object: &Value, addon: &str) -> Result<(), ApiError> {
    let Some(scope) = scope(object) else {
        return Ok(());
    };
    let version =
        |object: &Value| text(object, &["metadata", "annotations", VERSION_ANNOTATION]).to_owned();
    match find(registry, &scope, name(object))? {
        None => registry
            .create(&scope, object.clone(), FieldValidation::Ignore)
            .map(drop),
        Some(old) if is_deleting(&old) || version(&old) == version(object) => Ok(()),
        Some(old) if !is_own(&old, addon) => {
            let message = format!(
                "The add-on {addon} has an object with this name, but this one is not from kubelik. \
                 It stays as it is."
            );
            let kind = EventKind::Warning;
            record_once(registry, &old, MANAGER, kind, "AddonConflict", &message);
            Ok(())
        }
        Some(old) => {
            let mut patch = object.clone();
            patch["metadata"]["uid"] = old["metadata"]["uid"].clone();
            registry
                .patch(
                    &scope,
                    name(object),
                    Part::Main,
                    PatchType::Merge,
                    &patch,
                    FieldValidation::Ignore,
                )
                .map(drop)
        }
    }
}

fn is_own(object: &Value, addon: &str) -> bool {
    at(object, &["metadata", "labels", ADDON_LABEL]) == addon
}

/// Delete an object unless a user created it.
fn remove(registry: &Registry, object: &Value, addon: &str) -> Result<(), ApiError> {
    let Some(scope) = scope(object) else {
        return Ok(());
    };
    let Some(old) = find(registry, &scope, name(object))? else {
        return Ok(());
    };
    if !is_own(&old, addon) || is_deleting(&old) {
        return Ok(());
    }
    let options = DeleteOptions {
        uid: old["metadata"]["uid"].as_str().map(str::to_owned),
        ..DeleteOptions::default()
    };
    registry.delete(&scope, name(object), &options).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_objects_are_known() {
        for (addon, list, _) in ADDONS {
            let count = serde_json::from_str::<Value>(list).expect("valid JSON")["items"]
                .as_array()
                .map_or(0, Vec::len);
            let objects = objects(addon, list);
            assert!(count > 0 && objects.len() == count);
            for object in &objects {
                let scope = scope(object).expect("a known type");
                assert_eq!(scope.namespace.is_some(), scope.resource.namespaced);
                assert_eq!(object["metadata"]["labels"][ADDON_LABEL], addon);
            }
        }
    }
}
