//! Lists the groups of the API, and publishes what servers need that add their own ones.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::Pass;
use crate::api::aggregation::{self, MANAGED_LABEL};
use crate::api::document::{is_deleting, name, text};
use crate::api::{
    API_SERVICES, ApiError, CONFIG_MAPS, DeleteOptions, FieldValidation, Part, ROLES, Resource,
    Scope,
};
use crate::pki::FRONT_CLIENT;

const SYSTEM: &str = "kube-system";
/// Libraries for such servers look for this ConfigMap when they start.
const AUTHENTICATION: &str = "extension-apiserver-authentication";

pub(super) fn reconcile(
    pass: &mut Pass,
    ca_certificate: &str,
    front_ca: &str,
) -> Result<(), ApiError> {
    list_groups(pass)?;
    let list = |value: &str| json!([value]).to_string();
    let map = json!({
        "metadata": {"name": AUTHENTICATION},
        "data": {
            "client-ca-file": ca_certificate,
            "requestheader-allowed-names": list(FRONT_CLIENT),
            "requestheader-client-ca-file": front_ca,
            "requestheader-extra-headers-prefix": list("X-Remote-Extra-"),
            "requestheader-group-headers": list("X-Remote-Group"),
            "requestheader-uid-headers": list("X-Remote-Uid"),
            "requestheader-username-headers": list("X-Remote-User"),
        },
    });
    let role = json!({
        "metadata": {
            "name": format!("{AUTHENTICATION}-reader"),
            "labels": {"kubernetes.io/bootstrapping": "rbac-defaults"},
            "annotations": {"rbac.authorization.kubernetes.io/autoupdate": "true"},
        },
        "rules": [{
            "apiGroups": [""],
            "resources": ["configmaps"],
            "resourceNames": [AUTHENTICATION],
            "verbs": ["get", "list", "watch"],
        }],
    });
    for (resource, key, object) in [(&CONFIG_MAPS, "data", map), (&ROLES, "rules", role)] {
        let result = write(pass, resource, key, &object);
        pass.check(&object, result);
    }
    Ok(())
}

/// Create an object, or restore one of its fields.
fn write(
    pass: &Pass,
    resource: &'static Resource,
    key: &str,
    object: &Value,
) -> Result<(), ApiError> {
    let scope = Scope {
        resource,
        namespace: Some(SYSTEM.to_owned()),
    };
    match pass.registry.get(&scope, name(object)) {
        Ok(old) if is_deleting(&old) || old[key] == object[key] => Ok(()),
        Ok(old) => pass
            .patch(resource, &old, Part::Main, json!({key: object[key]}))
            .map(drop),
        Err(error) if error.code == 404 => pass
            .registry
            .create(&scope, object.clone(), FieldValidation::Ignore)
            .map(drop),
        Err(error) => Err(error),
    }
}

/// Every version of a group has an entry. Users can add others, which refer to a Service.
fn list_groups(pass: &mut Pass) -> Result<(), ApiError> {
    let present = pass.list(&API_SERVICES)?;
    let wanted = aggregation::local_entries(&pass.registry.types());
    let names: HashSet<_> = wanted.iter().map(|(entry, _)| name(entry)).collect();
    for (entry, is_own) in &wanted {
        let old = present.iter().find(|other| name(other) == name(entry));
        let result = match old {
            None => create(pass, entry),
            Some(old) => restore(pass, old, entry, *is_own),
        };
        pass.check(entry, result);
    }
    for old in &present {
        if !is_managed(old) || is_deleting(old) || names.contains(name(old)) {
            continue;
        }
        let options = DeleteOptions {
            uid: Some(text(old, &["metadata", "uid"]).to_owned()),
            ..DeleteOptions::default()
        };
        let result = pass.registry.delete(&scope(), name(old), &options);
        pass.check(old, result.map(drop));
    }
    Ok(())
}

fn scope() -> Scope {
    Scope {
        resource: &API_SERVICES,
        namespace: None,
    }
}

fn is_managed(entry: &Value) -> bool {
    !entry["metadata"]["labels"][MANAGED_LABEL].is_null()
}

fn create(pass: &Pass, entry: &Value) -> Result<(), ApiError> {
    let written = pass
        .registry
        .create(&scope(), entry.clone(), FieldValidation::Ignore);
    written.map(drop)
}

fn restore(pass: &Pass, old: &Value, entry: &Value, is_own: bool) -> Result<(), ApiError> {
    // Somebody can answer for a group of custom types instead.
    if is_deleting(old) || !is_own && !is_managed(old) {
        return Ok(());
    }
    let label = |entry: &Value| entry["metadata"]["labels"][MANAGED_LABEL].clone();
    let mut old = old.clone();
    if old["spec"] != entry["spec"] || label(&old) != label(entry) {
        // These fields are not possible for local entries.
        let mut spec = entry["spec"].clone();
        for key in ["caBundle", "insecureSkipTLSVerify", "service"] {
            spec[key] = Value::Null;
        }
        let patch = json!({
            "metadata": {"labels": {MANAGED_LABEL: label(entry)}},
            "spec": spec,
        });
        old = pass.patch(&API_SERVICES, &old, Part::Main, patch)?;
    }
    let condition = super::condition(&old, "Available");
    if condition.is_none_or(|condition| condition["reason"] != "Local") {
        let status = json!({"status": {"conditions": [aggregation::local_condition()]}});
        pass.patch(&API_SERVICES, &old, Part::Status, status)?;
    }
    Ok(())
}
