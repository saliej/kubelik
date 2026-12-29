//! The `scale` subresource, which changes the size of all kinds of workloads in the same way.

use serde_json::{Value, json};

use super::document::{at, text};
use super::selector::{format_selector, selector_of};
use super::{
    ApiError, Edit, FieldValidation, Guard, Part, PatchType, Registry, Resource, Scope, patch,
};

/// How to change a scale.
pub(crate) enum Change<'a> {
    Replace(&'a Value),
    Patch(PatchType, &'a Value),
}

/// Describe the size of a workload.
fn describe(object: &Value) -> Value {
    let mut scale = json!({
        "kind": "Scale",
        "apiVersion": "autoscaling/v1",
        "metadata": {},
        "spec": {"replicas": at(object, &["spec", "replicas"]).as_i64().unwrap_or(0)},
        "status": {
            "replicas": at(object, &["status", "replicas"]).as_i64().unwrap_or(0),
            "selector": format_selector(&selector_of(object)),
        },
    });
    for key in [
        "name",
        "namespace",
        "uid",
        "resourceVersion",
        "creationTimestamp",
    ] {
        scale["metadata"][key] = object["metadata"][key].clone();
    }
    scale
}

/// Copy the size from a scale to a workload.
fn apply(resource: &Resource, object: &Value, scale: &Value) -> Result<Value, ApiError> {
    let name = text(object, &["metadata", "name"]);
    let replicas = match at(scale, &["spec", "replicas"]) {
        Value::Null => 0,
        value => value.as_i64().ok_or_else(|| {
            ApiError::bad_request(format!("spec.replicas of {name:?} must be a number"))
        })?,
    };
    for key in ["name", "uid", "resourceVersion"] {
        let requested = text(scale, &["metadata", key]);
        if !requested.is_empty() && requested != text(object, &["metadata", key]) {
            return Err(ApiError::changed(resource, name));
        }
    }
    let mut new = object.clone();
    new["spec"]["replicas"] = replicas.into();
    Ok(new)
}

impl Registry {
    pub fn scale(&self, scope: &Scope, name: &str) -> Result<Value, ApiError> {
        Ok(describe(&self.get(scope, name)?))
    }

    pub(crate) fn change_scale(
        &self,
        scope: &Scope,
        name: &str,
        change: &Change,
        guard: Guard,
    ) -> Result<Value, ApiError> {
        let validation = FieldValidation::Ignore;
        let written = self.modify(scope, name, Part::Scale, validation, guard, |old| {
            let mut scale = describe(old);
            match change {
                Change::Replace(new) => scale = (*new).clone(),
                Change::Patch(kind, change) => patch::apply(&mut scale, *kind, change)?,
            }
            apply(scope.resource, old, &scale).map(Edit::Other)
        })?;
        Ok(describe(&written.object))
    }
}

#[cfg(test)]
mod tests {
    use super::super::DEPLOYMENTS;
    use super::*;

    #[test]
    fn scales_change_only_the_size() {
        let object = json!({
            "metadata": {"name": "web", "resourceVersion": "5"},
            "spec": {"replicas": 2, "paused": true, "selector": {"matchLabels": {"app": "web"}}},
            "status": {"replicas": 1},
        });
        let mut scale = describe(&object);
        assert_eq!(
            scale["status"],
            json!({"replicas": 1, "selector": "app=web"})
        );
        scale["spec"]["replicas"] = 3.into();
        let new = apply(&DEPLOYMENTS, &object, &scale).expect("apply");
        assert_eq!(new["spec"]["replicas"], 3);
        assert_eq!(new["spec"]["paused"], true);
        scale["metadata"]["resourceVersion"] = "4".into();
        assert_eq!(
            apply(&DEPLOYMENTS, &object, &scale).expect_err("old").code,
            409
        );
    }
}
