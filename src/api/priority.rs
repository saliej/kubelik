//! PriorityClasses, and how Pods get their priority.

use serde_json::{Value, json};

use super::document::{set_default, text};
use super::error::Cause;

/// Larger values are for the system.
const MAX_VALUE: i64 = 1_000_000_000;
const SYSTEM_PREFIX: &str = "system-";
const SYSTEM_CLASSES: [(&str, i64, &str); 2] = [
    (
        "system-cluster-critical",
        2_000_000_000,
        "Used for system critical pods that must run in the cluster, but can be moved to another \
         node if necessary.",
    ),
    (
        "system-node-critical",
        2_000_001_000,
        "Used for system critical pods that must not be moved from their current node.",
    ),
];
const POLICIES: [&str; 2] = ["PreemptLowerPriority", "Never"];

/// The classes that every cluster has.
pub(super) fn system_classes() -> impl Iterator<Item = Value> {
    SYSTEM_CLASSES.into_iter().map(|(name, value, description)| {
        json!({"metadata": {"name": name}, "value": value, "description": description})
    })
}

pub(super) fn set_defaults(class: &mut Value) {
    set_default(class, "preemptionPolicy", POLICIES[0]);
}

pub(super) fn validate(class: &Value, causes: &mut Vec<Cause>) {
    let name = text(class, &["metadata", "name"]);
    let value = class["value"].as_i64().unwrap_or(0);
    let is_system = SYSTEM_CLASSES
        .iter()
        .any(|known| (known.0, known.1) == (name, value));
    if name.starts_with(SYSTEM_PREFIX) && !is_system {
        let detail = "names that start with 'system-' are reserved for the system";
        causes.push(Cause::forbidden("metadata.name", detail));
    } else if value > MAX_VALUE && !is_system {
        let detail = format!("maximum allowed value of a user defined priority is {MAX_VALUE}");
        causes.push(Cause::forbidden("value", &detail));
    }
    let policy = &class["preemptionPolicy"];
    if !POLICIES.iter().any(|known| policy == known) {
        let detail = format!("must be one of: {}", POLICIES.join(", "));
        causes.push(Cause::invalid("preemptionPolicy", policy, &detail));
    }
}

pub(super) fn validate_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    for field in ["value", "preemptionPolicy"] {
        if new[field] != old[field] {
            causes.push(Cause::forbidden(field, "may not be changed in an update"));
        }
    }
}

/// Copy the priority to a new Pod. `classes` are all PriorityClasses.
pub(super) fn apply(pod: &mut Value, classes: &[Value]) -> Result<(), String> {
    let wanted = text(pod, &["spec", "priorityClassName"]).to_owned();
    let class = if wanted.is_empty() {
        // If there are several, the lowest one does the least harm.
        let defaults = classes
            .iter()
            .filter(|class| class["globalDefault"] == true);
        defaults.min_by_key(|class| class["value"].as_i64())
    } else {
        let mut classes = classes.iter();
        let class = classes.find(|class| text(class, &["metadata", "name"]) == wanted);
        Some(class.ok_or_else(|| format!("no PriorityClass with name {wanted} was found"))?)
    };
    let (value, policy) = match class {
        // The API fills in all fields.
        Some(class) => (class["value"].clone(), class["preemptionPolicy"].clone()),
        None => (json!(0), json!(POLICIES[0])),
    };
    let Some(spec) = pod.get_mut("spec").filter(|spec| spec.is_object()) else {
        return Ok(());
    };
    for (field, value) in [("priority", value), ("preemptionPolicy", policy)] {
        if spec
            .get(field)
            .is_some_and(|given| !given.is_null() && *given != value)
        {
            return Err(format!(
                "the {field} of the pod ({}) must not be provided in the pod spec; priority \
                 admission computed {value} from the PriorityClass",
                spec[field]
            ));
        }
        spec[field] = value;
    }
    if let Some(class) = class {
        spec["priorityClassName"] = class["metadata"]["name"].clone();
    }
    Ok(())
}
