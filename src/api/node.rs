use serde_json::Value;

use super::document::{at, items, now_timestamp, text};
use super::error::Cause;
use super::validation::{is_label_value, is_qualified_name, one_of};

fn evicting(node: &mut Value) -> impl Iterator<Item = &mut Value> {
    let taints = node.pointer_mut("/spec/taints");
    let taints = taints.and_then(Value::as_array_mut);
    taints
        .into_iter()
        .flatten()
        .filter(|taint| taint["effect"] == "NoExecute")
}

/// Remember since when Pods have to leave, for those that tolerate this for a while.
pub(super) fn set_defaults(node: &mut Value) {
    for taint in evicting(node).filter(|taint| taint["timeAdded"].is_null()) {
        taint["timeAdded"] = now_timestamp().into();
    }
}

/// Clients do not know the time, so that it is missing if they send all taints again.
pub(super) fn keep_times(new: &mut Value, old: &Value) {
    let before = items(at(old, &["spec", "taints"]));
    for taint in evicting(new).filter(|taint| taint["timeAdded"].is_null()) {
        let is_same = |other: &&Value| {
            ["key", "effect"]
                .iter()
                .all(|key| other[*key] == taint[*key])
        };
        if let Some(same) = before.iter().find(is_same) {
            taint["timeAdded"] = same["timeAdded"].clone();
        }
    }
}

pub(super) fn validate(node: &Value, causes: &mut Vec<Cause>) {
    for (index, taint) in items(at(node, &["spec", "taints"])).iter().enumerate() {
        let field = format!("spec.taints[{index}]");
        if !is_qualified_name(text(taint, &["key"])) {
            let detail = "must be a valid label key";
            causes.push(Cause::invalid(
                format!("{field}.key"),
                &taint["key"],
                detail,
            ));
        }
        if !is_label_value(text(taint, &["value"])) {
            let detail = "must be a valid label value";
            causes.push(Cause::invalid(
                format!("{field}.value"),
                &taint["value"],
                detail,
            ));
        }
        let effect = format!("{field}.effect");
        if text(taint, &["effect"]).is_empty() {
            causes.push(Cause::required(effect, ""));
        } else {
            let effects = ["NoSchedule", "PreferNoSchedule", "NoExecute"];
            one_of(taint, &["effect"], &effect, &effects, causes);
        }
    }
}
