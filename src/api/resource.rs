//! The resource types that the API serves.

use k8s_openapi::api::core::v1::{Namespace, Node, Pod};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::error::Cause;
use super::{namespace, node, pod};

/// How one resource type behaves. Everything else is the same for all types.
pub struct Resource {
    pub kind: &'static str,
    pub plural: &'static str,
    pub singular: &'static str,
    pub short_names: &'static [&'static str],
    pub categories: &'static [&'static str],
    pub namespaced: bool,
    /// Converts a document to the Kubernetes type and back, which drops unknown fields.
    pub(super) decode: fn(&Value) -> Result<Value, String>,
    /// Sets the initial state of a new object.
    pub(super) prepare: fn(&mut Value),
    pub(super) set_defaults: fn(&mut Value),
    pub(super) validate: fn(&Value, &mut Vec<Cause>),
    /// Checks a change: the new object, then the old one.
    pub(super) validate_update: fn(&Value, &Value, &mut Vec<Cause>),
    /// Paths that field selectors support, besides the name and the namespace.
    pub(super) selectable_fields: &'static [&'static str],
    /// Whether `metadata.generation` counts changes of `spec`.
    pub(super) has_generation: bool,
}

pub(super) static NAMESPACES: Resource = Resource {
    kind: "Namespace",
    plural: "namespaces",
    singular: "namespace",
    short_names: &["ns"],
    categories: &[],
    namespaced: false,
    decode: decode::<Namespace>,
    prepare: namespace::prepare,
    set_defaults: namespace::set_defaults,
    validate: namespace::validate,
    validate_update: |_, _, _| {},
    selectable_fields: &["status.phase"],
    has_generation: false,
};

pub(super) static NODES: Resource = Resource {
    kind: "Node",
    plural: "nodes",
    singular: "node",
    short_names: &["no"],
    categories: &[],
    namespaced: false,
    decode: decode::<Node>,
    prepare: |_| {},
    set_defaults: |_| {},
    validate: node::validate,
    validate_update: |_, _, _| {},
    selectable_fields: &["spec.unschedulable"],
    has_generation: false,
};

pub(super) static PODS: Resource = Resource {
    kind: "Pod",
    plural: "pods",
    singular: "pod",
    short_names: &["po"],
    categories: &["all"],
    namespaced: true,
    decode: decode::<Pod>,
    prepare: pod::prepare,
    set_defaults: pod::set_defaults,
    validate: pod::validate,
    validate_update: pod::validate_update,
    selectable_fields: &[
        "spec.nodeName",
        "spec.restartPolicy",
        "spec.schedulerName",
        "spec.serviceAccountName",
        "status.phase",
        "status.podIP",
    ],
    has_generation: true,
};

/// All types of the core group, version v1.
pub static RESOURCES: [&Resource; 3] = [&NAMESPACES, &NODES, &PODS];

impl Resource {
    pub fn find(plural: &str) -> Option<&'static Resource> {
        RESOURCES
            .into_iter()
            .find(|resource| resource.plural == plural)
    }

    pub fn list_kind(&self) -> String {
        format!("{}List", self.kind)
    }

    /// Entries for the discovery document of the group.
    pub fn discovery(&self) -> Vec<Value> {
        let mut main = json!({
            "name": self.plural,
            "singularName": self.singular,
            "namespaced": self.namespaced,
            "kind": self.kind,
            "verbs": ["create", "delete", "get", "list", "patch", "update", "watch"],
            "shortNames": self.short_names,
        });
        if !self.categories.is_empty() {
            main["categories"] = json!(self.categories);
        }
        let mut entries = vec![
            main,
            json!({
                "name": format!("{}/status", self.plural),
                "singularName": "",
                "namespaced": self.namespaced,
                "kind": self.kind,
                "verbs": ["get", "patch", "update"],
            }),
        ];
        if self.kind == "Pod" {
            entries.push(json!({
                "name": "pods/binding",
                "singularName": "",
                "namespaced": true,
                "kind": "Binding",
                "verbs": ["create"],
            }));
        }
        entries
    }
}

fn decode<T: DeserializeOwned + Serialize>(document: &Value) -> Result<Value, String> {
    let object: T = serde_path_to_error::deserialize(document)
        .map_err(|error| format!("{}: {}", error.path(), error.inner()))?;
    serde_json::to_value(object).map_err(|error| error.to_string())
}
