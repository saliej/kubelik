//! Compares the add-ons in the cluster with their definitions.

use serde::Serialize;
use serde_json::{Map, Value};

use super::{ADDONS, find, is_own, objects, scope};
use crate::api::document::{at, is_deleting, items, name, text};
use crate::api::{ApiError, DEPLOYMENTS, Registry, complete};
use crate::config::AddonsConfig;

/// Whether a part of the cluster works.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum State {
    Ok,
    /// The configuration does not enable it, or it cannot run here.
    Disabled,
    Starting,
    Failed,
}

/// An object that somebody changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Drift {
    pub(crate) kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) namespace: Option<String>,
    pub(crate) name: String,
    /// Paths of the fields.
    pub(crate) fields: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct AddonStatus {
    pub(crate) name: &'static str,
    pub(crate) state: State,
    /// Why it is not in the state `ok`.
    pub(crate) message: String,
    pub(crate) drift: Vec<Drift>,
}

/// The status of all add-ons. Without a configuration they cannot run.
pub(crate) fn status(
    registry: &Registry,
    config: Option<&AddonsConfig>,
) -> Result<Vec<AddonStatus>, ApiError> {
    ADDONS
        .iter()
        .map(|(addon, list, is_enabled)| {
            let mut status = AddonStatus {
                name: addon,
                state: State::Ok,
                message: String::new(),
                drift: Vec::new(),
            };
            if config.is_some_and(is_enabled) {
                for object in objects(addon, list) {
                    check(registry, &object, &mut status)?;
                }
            } else {
                status.state = State::Disabled;
            }
            Ok(status)
        })
        .collect()
}

fn check(registry: &Registry, object: &Value, status: &mut AddonStatus) -> Result<(), ApiError> {
    let Some(scope) = scope(object) else {
        return Ok(());
    };
    let label = match &scope.namespace {
        Some(namespace) => format!("{} {namespace}/{}", scope.resource.kind, name(object)),
        None => format!("{} {}", scope.resource.kind, name(object)),
    };
    let mut set = |state: State, message: String| {
        // The first and most important problem is enough.
        if status.state == State::Ok || status.state == State::Starting && state == State::Failed {
            (status.state, status.message) = (state, message);
        }
    };
    let found = find(registry, &scope, name(object))?.filter(|found| !is_deleting(found));
    let Some(found) = found else {
        // The controllers are about to create it.
        set(State::Starting, format!("{label} does not exist yet"));
        return Ok(());
    };
    if !is_own(&found, status.name) {
        set(State::Failed, format!("{label} is not from kubelik"));
        return Ok(());
    }
    if scope.resource.is(&DEPLOYMENTS) {
        let number = |path: &[&str]| at(&found, path).as_i64().unwrap_or(0);
        let wanted = number(&["spec", "replicas"]);
        let available = number(&["status", "availableReplicas"]);
        let is_known =
            number(&["status", "observedGeneration"]) >= number(&["metadata", "generation"]);
        if !is_known || available < wanted {
            let conditions = items(at(&found, &["status", "conditions"]));
            let has_failed = conditions.iter().any(|condition| {
                condition["type"] == "Progressing" && condition["status"] == "False"
            });
            let state = if has_failed {
                State::Failed
            } else {
                State::Starting
            };
            set(
                state,
                format!("{label}: {available} of {wanted} Pods are available"),
            );
        }
    }
    let fields = differences(&complete(scope.resource, object)?, &found);
    if !fields.is_empty() {
        status.drift.push(Drift {
            kind: scope.resource.kind.to_owned(),
            namespace: scope.namespace,
            name: name(object).to_owned(),
            fields,
        });
    }
    Ok(())
}

/// Fields that the server fills in. The definitions of add-ons do not contain them.
const ASSIGNED: [&str; 9] = [
    "spec.clusterIP",
    "spec.clusterIPs",
    "spec.healthCheckNodePort",
    "spec.ipFamilies",
    "spec.ipFamilyPolicy",
    "spec.ports.nodePort",
    // From `kubectl rollout restart`, which does not change what runs.
    "spec.template.metadata.annotations.kubectl.kubernetes.io/restartedAt",
    "secrets",
    "imagePullSecrets",
];

/// The paths of all fields that differ from the definition.
fn differences(wanted: &Value, found: &Value) -> Vec<String> {
    let mut fields = Vec::new();
    let empty = Map::new();
    let wanted_fields = wanted.as_object().unwrap_or(&empty);
    let mut keys: Vec<_> = wanted_fields.keys().collect();
    keys.extend(found.as_object().unwrap_or(&empty).keys());
    keys.sort_unstable();
    keys.dedup();
    for key in keys {
        match key.as_str() {
            "apiVersion" | "kind" | "status" => {}
            // Everybody can add labels and annotations. Only changes of the own ones count.
            "metadata" => {
                for part in ["labels", "annotations"] {
                    let own = at(wanted, &["metadata", part]).as_object();
                    for (key, value) in own.into_iter().flatten() {
                        if text(found, &["metadata", part, key]) != value {
                            fields.push(format!("metadata.{part}.{key}"));
                        }
                    }
                }
            }
            _ => compare(&wanted[key], &found[key], key, key, &mut fields),
        }
    }
    fields
}

/// Compare two values. `path` is shown to users, and `field` is the same without indexes.
fn compare(wanted: &Value, found: &Value, path: &str, field: &str, fields: &mut Vec<String>) {
    match (wanted, found) {
        _ if wanted == found || is_empty(wanted) && is_empty(found) => {}
        (Value::Null, _) if ASSIGNED.contains(&field) => {}
        (Value::Object(first), Value::Object(second)) => {
            let mut keys: Vec<_> = first.keys().chain(second.keys()).collect();
            keys.sort_unstable();
            keys.dedup();
            for key in keys {
                let (path, field) = (format!("{path}.{key}"), format!("{field}.{key}"));
                compare(&wanted[key], &found[key], &path, &field, fields);
            }
        }
        // For example annotations that only exist because of an assigned one.
        (Value::Null, Value::Object(second)) => {
            for (key, value) in second {
                let (path, field) = (format!("{path}.{key}"), format!("{field}.{key}"));
                compare(&Value::Null, value, &path, &field, fields);
            }
        }
        (Value::Array(first), Value::Array(second)) if first.len() == second.len() => {
            for (index, (wanted, found)) in first.iter().zip(second).enumerate() {
                compare(wanted, found, &format!("{path}[{index}]"), field, fields);
            }
        }
        _ => fields.push(path.to_owned()),
    }
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Object(fields) => fields.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::String(text) => text.is_empty(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::api::{CONFIG_MAPS, FieldValidation, Part, PatchType, Scope};
    use crate::datastore::Store;

    #[test]
    fn differences_name_the_changed_fields() {
        let wanted = json!({
            "metadata": {"labels": {"a": "1"}, "annotations": {"v": "1"}},
            "spec": {"ports": [{"port": 53}], "replicas": 1, "template": {"metadata": {}}},
        });
        let mut found = wanted.clone();
        found["metadata"]["labels"]["other"] = "2".into();
        found["metadata"]["uid"] = "3".into();
        found["status"]["ready"] = 1.into();
        found["spec"]["clusterIP"] = "10.0.0.1".into();
        found["spec"]["ports"][0]["nodePort"] = 30_000.into();
        found["spec"]["template"]["metadata"]["annotations"] =
            json!({"kubectl.kubernetes.io/restartedAt": "now"});
        found["spec"]["selector"] = json!({});
        assert!(differences(&wanted, &found).is_empty());

        found["metadata"]["labels"]["a"] = "2".into();
        found["spec"]["ports"][0]["port"] = 54.into();
        found["spec"]["replicas"] = Value::Null;
        found["spec"]["paused"] = true.into();
        found["spec"]["template"]["metadata"]["annotations"]["b"] = "c".into();
        assert_eq!(
            differences(&wanted, &found),
            [
                "metadata.labels.a",
                "spec.paused",
                "spec.ports[0].port",
                "spec.replicas",
                "spec.template.metadata.annotations.b",
            ]
        );
        found["spec"]["ports"] = json!([]);
        assert!(differences(&wanted, &found).contains(&"spec.ports".to_owned()));
    }

    #[test]
    fn changed_and_foreign_objects_are_reported() {
        let dir = tempfile::tempdir().expect("create temp directory");
        let store = Store::open(&dir.path().join("kubelik.db")).expect("open datastore");
        let registry = Registry::new(store).expect("create registry");
        let config = AddonsConfig {
            dns: true,
            ingress: true,
            load_balancer: true,
            storage: false,
        };
        let map = json!({"metadata": {"name": "coredns"}});
        let system = |resource| Scope {
            resource,
            namespace: Some("kube-system".to_owned()),
        };
        let ignore = FieldValidation::Ignore;
        let maps = system(&CONFIG_MAPS);
        registry.create(&maps, map, ignore).expect("create");

        let check = || status(&registry, Some(&config)).expect("status");
        assert_eq!(check()[1].state, State::Starting);
        assert!(super::super::reconcile(&registry, &config).is_empty());
        let found = check();
        assert_eq!(found[0].state, State::Failed);
        assert_eq!(
            found[0].message,
            "ConfigMap kube-system/coredns is not from kubelik"
        );
        // The server fills in some fields, but they are no changes.
        assert!(
            found.iter().all(|addon| addon.drift.is_empty()),
            "{found:?}"
        );
        assert_eq!(found[1].state, State::Starting);
        assert_eq!(found[2].state, State::Disabled);

        let deployments = system(&DEPLOYMENTS);
        let patch = |part, change: &Value| {
            let kind = PatchType::Merge;
            let result = registry.patch(&deployments, "traefik", part, kind, change, ignore);
            result.expect("patch").object
        };
        let new = patch(Part::Main, &json!({"spec": {"replicas": 2}}));
        let generation = &new["metadata"]["generation"];
        let ready = json!({"observedGeneration": generation, "availableReplicas": 2});
        patch(Part::Status, &json!({"status": ready}));
        let found = check().remove(1);
        assert_eq!(found.state, State::Ok);
        assert_eq!(found.drift[0].name, "traefik");
        assert_eq!(found.drift[0].fields, ["spec.replicas"]);
        assert!(
            status(&registry, None)
                .expect("status")
                .iter()
                .all(|addon| addon.state == State::Disabled)
        );
    }
}
