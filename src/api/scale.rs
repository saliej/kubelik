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

/// Get the size of a workload: what is wanted, and what exists.
pub(crate) fn replicas(resource: &Resource, object: &Value) -> [i64; 2] {
    let scale = resource
        .custom
        .as_ref()
        .and_then(|custom| custom.scale.as_ref());
    let get = |path: &[&str]| at(object, path).as_i64().unwrap_or(0);
    match scale {
        Some(scale) => [&scale.wanted, &scale.present].map(|path| get(&borrow(path))),
        None => [get(&["spec", "replicas"]), get(&["status", "replicas"])],
    }
}

fn borrow(path: &[String]) -> Vec<&str> {
    path.iter().map(String::as_str).collect()
}

/// The selector for the Pods of a workload in the form of a text.
pub(crate) fn selector(resource: &Resource, object: &Value) -> String {
    let Some(custom) = &resource.custom else {
        return format_selector(&selector_of(object));
    };
    let path = custom
        .scale
        .as_ref()
        .and_then(|scale| scale.selector.as_ref());
    path.map_or(String::new(), |path| text(object, &borrow(path)).to_owned())
}

/// The group, the version, and the kind of the subresource.
pub(super) const KIND: (&str, &str, &str) = ("autoscaling", "v1", "Scale");

/// Describe the size of a workload.
pub(super) fn describe(resource: &Resource, object: &Value) -> Value {
    let [wanted, present] = replicas(resource, object);
    let mut scale = json!({
        "kind": "Scale",
        "apiVersion": "autoscaling/v1",
        "metadata": {},
        "spec": {"replicas": wanted},
        "status": {
            "replicas": present,
            "selector": selector(resource, object),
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
pub(super) fn apply(resource: &Resource, object: &Value, scale: &Value) -> Result<Value, ApiError> {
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
    let namespace = text(scale, &["metadata", "namespace"]);
    if !namespace.is_empty() && namespace != text(object, &["metadata", "namespace"]) {
        let message = "the namespace of the object does not match the namespace of the request";
        return Err(ApiError::bad_request(message));
    }
    let mut new = object.clone();
    let custom = resource.custom.as_ref();
    let Some(scale) = custom.and_then(|custom| custom.scale.as_ref()) else {
        new["spec"]["replicas"] = replicas.into();
        return Ok(new);
    };
    let mut place = &mut new;
    for key in &scale.wanted {
        if place.is_null() {
            *place = json!({});
        }
        let fields = place.as_object_mut();
        let fields = fields.ok_or_else(|| ApiError::bad_request("the object has no size"))?;
        place = fields.entry(key.as_str()).or_insert(Value::Null);
    }
    *place = replicas.into();
    Ok(new)
}

impl Registry {
    pub fn scale(&self, scope: &Scope, name: &str) -> Result<Value, ApiError> {
        Ok(describe(scope.resource, &self.get(scope, name)?))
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
            let mut scale = describe(scope.resource, old);
            match change {
                Change::Replace(new) => scale = (*new).clone(),
                Change::Patch(kind, change) => patch::apply(&mut scale, *kind, change)?,
            }
            apply(scope.resource, old, &scale).map(Edit::Other)
        })?;
        Ok(describe(scope.resource, &written.object))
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
        let mut scale = describe(&DEPLOYMENTS, &object);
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
