//! RuntimeClasses, and what they add to Pods.

use serde_json::{Map, Value};

use super::document::{at, items, text};
use super::error::Cause;
use super::validation::{self, is_dns_label, quantity};

pub(super) fn validate(class: &Value, causes: &mut Vec<Cause>) {
    let handler = text(class, &["handler"]);
    if handler.is_empty() {
        causes.push(Cause::required("handler", ""));
    } else if !is_dns_label(handler) {
        let detail = "must consist of lower case letters, digits, and '-', and have at most 63 \
                      characters";
        causes.push(Cause::invalid("handler", &class["handler"], detail));
    }
    let amounts = at(class, &["overhead", "podFixed"]).as_object();
    for (resource, amount) in amounts.into_iter().flatten() {
        if quantity(amount).is_none_or(|amount| amount < 0.0) {
            let field = format!("overhead.podFixed[{resource}]");
            causes.push(Cause::invalid(field, amount, "must be a positive quantity"));
        }
    }
    let selector = at(class, &["scheduling", "nodeSelector"]);
    validation::labels(selector, "scheduling.nodeSelector", causes);
}

pub(super) fn validate_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    if new["handler"] != old["handler"] {
        let detail = "field is immutable";
        causes.push(Cause::invalid("handler", &new["handler"], detail));
    }
}

/// Add the overhead and the scheduling rules of the class to a new Pod. `None` if the Pod uses the
/// default runtime.
pub(super) fn apply(pod: &mut Value, class: Option<&Value>) -> Result<(), String> {
    let none = Value::Null;
    let class = class.unwrap_or(&none);
    let Some(spec) = pod.get_mut("spec").and_then(Value::as_object_mut) else {
        return Ok(());
    };

    let wanted = at(class, &["overhead", "podFixed"]);
    let given = spec.get("overhead").unwrap_or(&none);
    if wanted.is_null() {
        if given.as_object().is_some_and(|given| !given.is_empty()) {
            return Err(
                "pod rejected: Pod Overhead set without corresponding RuntimeClass defined Overhead"
                    .to_owned(),
            );
        }
    } else if given.is_null() || is_same_amount(given, wanted) {
        spec.insert("overhead".to_owned(), wanted.clone());
    } else {
        return Err(
            "pod rejected: Pod's Overhead doesn't match RuntimeClass's defined Overhead".to_owned(),
        );
    }

    let labels = at(class, &["scheduling", "nodeSelector"]).as_object();
    for (label, value) in labels.into_iter().flatten() {
        let selector = spec.entry("nodeSelector").or_insert(Value::Null);
        if selector.is_null() {
            *selector = Map::new().into();
        }
        let Some(selector) = selector.as_object_mut() else {
            break;
        };
        let given = selector.entry(label).or_insert_with(|| value.clone());
        if given != value {
            return Err(format!(
                "conflict: runtimeClass.scheduling.nodeSelector[{label}] = {value}; \
                 pod.spec.nodeSelector[{label}] = {given}"
            ));
        }
    }

    let added = items(at(class, &["scheduling", "tolerations"]));
    if !added.is_empty() {
        let mut tolerations = items(spec.get("tolerations").unwrap_or(&none)).to_vec();
        for toleration in added {
            if !tolerations.contains(toleration) {
                tolerations.push(toleration.clone());
            }
        }
        spec.insert("tolerations".to_owned(), tolerations.into());
    }
    Ok(())
}

fn is_same_amount(one: &Value, other: &Value) -> bool {
    let (Some(one), Some(other)) = (one.as_object(), other.as_object()) else {
        return false;
    };
    one.len() == other.len()
        && one.iter().all(|(resource, amount)| {
            let other = other.get(resource).and_then(quantity);
            other.is_some() && quantity(amount) == other
        })
}
