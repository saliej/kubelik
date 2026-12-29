use serde_json::{Value, json};

use super::document::{name, object_mut};
use super::error::Cause;

const NAME_LABEL: &str = "kubernetes.io/metadata.name";
/// Namespaces that the system needs.
pub(super) const PROTECTED: [&str; 2] = ["default", "kube-system"];

pub(super) fn prepare(namespace: &mut Value) {
    namespace["spec"] = json!({"finalizers": ["kubernetes"]});
    namespace["status"] = json!({"phase": "Active"});
}

pub(super) fn set_defaults(namespace: &mut Value) {
    let name = name(namespace).to_owned();
    if let Some(metadata) = namespace.get_mut("metadata")
        && let Some(labels) = object_mut(metadata, "labels")
    {
        labels.insert(NAME_LABEL.to_owned(), name.into());
    }
}

pub(super) fn validate(_: &Value, _: &mut Vec<Cause>) {}
