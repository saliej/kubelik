use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::Resource;
use super::document::{at, items, name, now_timestamp, object_mut};

/// Konex removes contents itself, so that this one never has to be waited for.
const OWN_FINALIZER: &str = "kubernetes";
const NAME_LABEL: &str = "kubernetes.io/metadata.name";
/// Namespaces that the system needs.
pub(super) const PROTECTED: [&str; 3] = ["default", "kube-node-lease", "kube-system"];

pub(super) fn prepare(namespace: &mut Value) {
    namespace["spec"] = json!({"finalizers": [OWN_FINALIZER]});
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

/// Whether somebody else has to finish before a namespace can go.
pub(super) fn has_finalizers(namespace: &Value) -> bool {
    let finalizers = items(at(namespace, &["spec", "finalizers"])).iter();
    finalizers.into_iter().any(|entry| entry != OWN_FINALIZER)
}

/// What still exists in a namespace that is being deleted.
#[derive(Debug, Default)]
pub(super) struct Remaining {
    objects: BTreeMap<String, usize>,
    finalizers: BTreeMap<String, usize>,
    has_pods: bool,
}

impl Remaining {
    pub(super) fn add(&mut self, resource: &Resource, object: &Value) {
        self.has_pods |= resource.kind == "Pod";
        let name = resource.qualify(resource.plural);
        *self.objects.entry(name).or_default() += 1;
        for finalizer in items(at(object, &["metadata", "finalizers"])) {
            let name = finalizer.as_str().unwrap_or_default().to_owned();
            *self.finalizers.entry(name).or_default() += 1;
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    pub(super) fn has_pods(&self) -> bool {
        self.has_pods
    }

    /// Write into the status why the namespace still exists. The conditions are those of upstream.
    pub(super) fn describe(&self, namespace: &mut Value) {
        let list = |counts: &BTreeMap<String, usize>, separator: &str| {
            let texts = counts.iter();
            let texts =
                texts.map(|(name, count)| format!("{name}{separator}{count} resource instances"));
            texts.collect::<Vec<_>>().join(", ")
        };
        let conditions = [
            (
                "NamespaceDeletionContentFailure",
                false,
                "ContentDeleted",
                "All content successfully deleted, may be waiting on finalization".to_owned(),
            ),
            if self.objects.is_empty() {
                (
                    "NamespaceContentRemaining",
                    false,
                    "ContentRemoved",
                    "All content successfully removed".to_owned(),
                )
            } else {
                (
                    "NamespaceContentRemaining",
                    true,
                    "SomeResourcesRemain",
                    format!(
                        "Some resources are remaining: {}",
                        list(&self.objects, " has ")
                    ),
                )
            },
            if self.finalizers.is_empty() {
                (
                    "NamespaceFinalizersRemaining",
                    false,
                    "ContentHasNoFinalizers",
                    "All content-preserving finalizers finished".to_owned(),
                )
            } else {
                (
                    "NamespaceFinalizersRemaining",
                    true,
                    "SomeFinalizersRemain",
                    format!(
                        "Some content in the namespace has finalizers remaining: {}",
                        list(&self.finalizers, " in ")
                    ),
                )
            },
        ];
        let old = items(at(namespace, &["status", "conditions"])).to_vec();
        let is_new = |entry: &&Value| conditions.iter().all(|(kind, ..)| entry["type"] != *kind);
        let mut all: Vec<_> = old.iter().filter(is_new).cloned().collect();
        for (kind, is_true, reason, message) in &conditions {
            let status = if *is_true { "True" } else { "False" };
            let previous = old.iter().find(|entry| entry["type"] == *kind);
            let time = previous
                .filter(|entry| entry["status"] == status)
                .map(|entry| entry["lastTransitionTime"].clone())
                .unwrap_or_else(|| now_timestamp().into());
            all.push(json!({
                "type": kind,
                "status": status,
                "lastTransitionTime": time,
                "reason": reason,
                "message": message,
            }));
        }
        if let Some(status) = object_mut(namespace, "status") {
            status.insert("conditions".to_owned(), all.into());
        }
    }
}
