use serde_json::Value;

use super::document::{at, items, text};
use super::error::Cause;
use super::validation::{is_label_value, is_qualified_name, one_of};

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
