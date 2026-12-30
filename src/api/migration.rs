//! Migrations of stored objects to the current version of their type (`storagemigration.k8s.io`).

use serde_json::Value;

use super::document::{at, items, text};
use super::error::Cause;

pub(crate) const GROUP: &str = "storagemigration.k8s.io";
/// The conditions of a migration, as in upstream.
pub(crate) const RUNNING: &str = "Running";
pub(crate) const SUCCEEDED: &str = "Succeeded";
pub(crate) const FAILED: &str = "Failed";
const STATUSES: [&str; 3] = ["True", "False", "Unknown"];

pub(super) fn validate(migration: &Value, causes: &mut Vec<Cause>) {
    if text(migration, &["spec", "resource", "resource"]).is_empty() {
        causes.push(Cause::required("spec.resource.resource", "Required value"));
    }
    let is_true = |kind: &str| {
        items(at(migration, &["status", "conditions"]))
            .iter()
            .any(|condition| condition["type"] == kind && condition["status"] == "True")
    };
    if is_true(SUCCEEDED) && is_true(FAILED) {
        let detail = "Both success and failed conditions cannot be true at the same time";
        causes.push(Cause::forbidden("status.conditions", detail));
    }
    if is_true(RUNNING) && (is_true(SUCCEEDED) || is_true(FAILED)) {
        let detail = "Running condition cannot be true when success or failed condition is true";
        causes.push(Cause::forbidden("status.conditions", detail));
    }
    for (index, condition) in items(at(migration, &["status", "conditions"]))
        .iter()
        .enumerate()
    {
        let path = |field: &str| format!("status.conditions[{index}].{field}");
        for field in ["type", "reason", "lastTransitionTime"] {
            if text(condition, &[field]).is_empty() {
                causes.push(Cause::required(path(field), "Required value"));
            }
        }
        let status = text(condition, &["status"]);
        if !STATUSES.contains(&status) {
            causes.push(Cause::unsupported(path("status"), status, &STATUSES));
        }
    }
}

/// A migration that ended stays that way, and the version that it started at stays.
pub(super) fn validate_status_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let version = text(old, &["status", "resourceVersion"]);
    if !version.is_empty() && text(new, &["status", "resourceVersion"]) != version {
        let value = &new["status"]["resourceVersion"];
        causes.push(Cause::invalid(
            "status.resourceVersion",
            value,
            "field is immutable",
        ));
    }
    let is_true = |migration: &Value, kind: &str| {
        items(at(migration, &["status", "conditions"]))
            .iter()
            .any(|condition| condition["type"] == kind && condition["status"] == "True")
    };
    for kind in [SUCCEEDED, FAILED] {
        if is_true(old, kind) && !is_true(new, kind) {
            let detail = format!("{kind} condition cannot be set to false once it is true");
            causes.push(Cause::forbidden("status.conditions", &detail));
        }
    }
}

pub(super) fn validate_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    if new["spec"] != old["spec"] {
        causes.push(Cause::invalid("spec", &new["spec"], "field is immutable"));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn causes(migration: &Value) -> Vec<String> {
        let mut causes = Vec::new();
        validate(migration, &mut causes);
        causes.into_iter().map(|cause| cause.field).collect()
    }

    #[test]
    fn a_migration_names_a_resource() {
        let valid = json!({"spec": {"resource": {"group": "", "resource": "secrets"}}});
        assert!(causes(&valid).is_empty());
        let empty = json!({"spec": {"resource": {"group": "apps"}}});
        assert_eq!(causes(&empty), ["spec.resource.resource"]);
    }

    #[test]
    fn a_migration_ends_in_one_way() {
        let condition = |kind: &str| {
            json!({"type": kind, "status": "True", "reason": "Test",
                "lastTransitionTime": "2026-01-01T00:00:00Z"})
        };
        let both = json!({"spec": {"resource": {"resource": "secrets"}},
            "status": {"conditions": [condition(SUCCEEDED), condition(FAILED)]}});
        assert_eq!(causes(&both), ["status.conditions"]);
        let running = json!({"spec": {"resource": {"resource": "secrets"}},
            "status": {"conditions": [condition(RUNNING), condition(FAILED)]}});
        assert_eq!(causes(&running), ["status.conditions"]);
    }

    #[test]
    fn a_migration_that_ended_stays_so() {
        let condition = |kind: &str, status: &str| {
            json!({"type": kind, "status": status, "reason": "Test",
                "lastTransitionTime": "2026-01-01T00:00:00Z"})
        };
        let old = json!({"status": {"resourceVersion": "5",
            "conditions": [condition(SUCCEEDED, "True")]}});
        let mut causes = Vec::new();
        validate_status_update(&old, &old, &mut causes);
        assert!(causes.is_empty());
        let reset = json!({"status": {"resourceVersion": "6",
            "conditions": [condition(SUCCEEDED, "False")]}});
        validate_status_update(&reset, &old, &mut causes);
        let fields: Vec<_> = causes.iter().map(|cause| cause.field.as_str()).collect();
        assert_eq!(fields, ["status.resourceVersion", "status.conditions"]);
        let wrong = json!({"spec": {"resource": {"resource": "secrets"}},
            "status": {"conditions": [{"type": "Running", "status": "Maybe"}]}});
        assert_eq!(
            super::tests::causes(&wrong),
            [
                "status.conditions[0].reason",
                "status.conditions[0].lastTransitionTime",
                "status.conditions[0].status",
            ]
        );
    }

    #[test]
    fn the_resource_of_a_migration_stays() {
        let old = json!({"spec": {"resource": {"resource": "secrets"}}});
        let new = json!({"spec": {"resource": {"resource": "configmaps"}}});
        let mut causes = Vec::new();
        validate_update(&new, &old, &mut causes);
        assert_eq!(causes.len(), 1);
        validate_update(&old, &old, &mut causes);
        assert_eq!(causes.len(), 1);
    }
}
