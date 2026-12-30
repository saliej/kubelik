//! HorizontalPodAutoscalers.

use serde_json::{Value, json};

use super::autoscaling_v1;
use super::document::{at, items, set_default, text};
use super::error::Cause;
use super::validation::{at_least_one, one_of, quantity};

pub(super) const GROUP: &str = "autoscaling";
/// The longest time that recommendations can count, and the longest period of a policy.
const MAX_WINDOW: i64 = 3600;
const MAX_PERIOD: i64 = 1800;
/// Each type of metric, and the field that describes it.
const SOURCES: [(&str, &str); 5] = [
    ("ContainerResource", "containerResource"),
    ("External", "external"),
    ("Object", "object"),
    ("Pods", "pods"),
    ("Resource", "resource"),
];

pub(super) fn set_defaults(autoscaler: &mut Value) {
    // Only the older version reads them.
    autoscaling_v1::take_round_trip(autoscaler);
    let Some(spec) = autoscaler.get_mut("spec").filter(|spec| spec.is_object()) else {
        return;
    };
    set_default(spec, "minReplicas", 1);
    if items(&spec["metrics"]).is_empty() {
        spec["metrics"] = json!([{
            "type": "Resource",
            "resource": {
                "name": "cpu",
                "target": {"type": "Utilization", "averageUtilization": 80},
            },
        }]);
    }
    if spec["behavior"].is_object() {
        for direction in ["scaleUp", "scaleDown"] {
            complete_rules(&mut spec["behavior"][direction], direction);
        }
    }
}

/// Fill in what the rules for one direction do not say.
fn complete_rules(rules: &mut Value, direction: &str) {
    if rules.is_null() {
        *rules = json!({});
    }
    let by_share = json!({"type": "Percent", "value": 100, "periodSeconds": 15});
    if direction == "scaleUp" {
        let by_count = json!({"type": "Pods", "value": 4, "periodSeconds": 15});
        set_default(rules, "policies", json!([by_count, by_share]));
        set_default(rules, "stabilizationWindowSeconds", 0);
    } else {
        set_default(rules, "policies", json!([by_share]));
    }
    set_default(rules, "selectPolicy", "Max");
}

/// The rules for one direction with all defaults.
pub(crate) fn rules(autoscaler: &Value, direction: &str) -> Value {
    let mut rules = at(autoscaler, &["spec", "behavior", direction]).clone();
    complete_rules(&mut rules, direction);
    // This one is not part of the object, because upstream has an option for it.
    set_default(&mut rules, "stabilizationWindowSeconds", 300);
    rules
}

fn required(value: &Value, key: &str, field: &str, causes: &mut Vec<Cause>) {
    if text(value, &[key]).is_empty() {
        causes.push(Cause::required(format!("{field}.{key}"), ""));
    }
}

pub(super) fn validate(autoscaler: &Value, causes: &mut Vec<Cause>) {
    let spec = at(autoscaler, &["spec"]);
    at_least_one(spec, "minReplicas", "spec", causes);
    let (least, most) = (&spec["minReplicas"], &spec["maxReplicas"]);
    match most.as_i64() {
        None | Some(0) => {
            let detail = "must be set and greater than 0";
            causes.push(Cause::required("spec.maxReplicas", detail));
        }
        Some(number) if number < least.as_i64().unwrap_or(1) => {
            let detail = "must be greater than or equal to `minReplicas`";
            causes.push(Cause::invalid("spec.maxReplicas", most, detail));
        }
        Some(_) => {}
    }
    validate_reference(&spec["scaleTargetRef"], "spec.scaleTargetRef", causes);
    for (index, metric) in items(&spec["metrics"]).iter().enumerate() {
        validate_metric(metric, &format!("spec.metrics[{index}]"), causes);
    }
    for direction in ["scaleUp", "scaleDown"] {
        let rules = at(spec, &["behavior", direction]);
        if rules.is_object() {
            validate_rules(rules, &format!("spec.behavior.{direction}"), causes);
        }
    }
}

fn validate_reference(reference: &Value, field: &str, causes: &mut Vec<Cause>) {
    for key in ["kind", "name"] {
        required(reference, key, field, causes);
        if text(reference, &[key]).contains(['/', '%']) {
            let detail = "may not contain '/' or '%'";
            causes.push(Cause::invalid(
                format!("{field}.{key}"),
                &reference[key],
                detail,
            ));
        }
    }
    let version = &reference["apiVersion"];
    if text(reference, &["apiVersion"]).matches('/').count() > 1 {
        let detail = "must have the form GROUP/VERSION";
        causes.push(Cause::invalid(
            format!("{field}.apiVersion"),
            version,
            detail,
        ));
    }
}

fn validate_metric(metric: &Value, field: &str, causes: &mut Vec<Cause>) {
    let types = SOURCES.map(|(name, _)| name);
    one_of(metric, &["type"], &format!("{field}.type"), &types, causes);
    let kind = text(metric, &["type"]);
    let Some((_, key)) = SOURCES.iter().find(|(name, _)| *name == kind) else {
        if kind.is_empty() {
            causes.push(Cause::required(format!("{field}.type"), ""));
        }
        return;
    };
    for (_, other) in SOURCES.iter().filter(|(_, other)| other != key) {
        if !metric[*other].is_null() {
            let detail = "must populate the given metric source only";
            causes.push(Cause::forbidden(format!("{field}.{other}"), detail));
        }
    }
    let (source, field) = (&metric[*key], format!("{field}.{key}"));
    if source.is_null() {
        let detail = "must populate information for the given metric source";
        causes.push(Cause::required(field, detail));
        return;
    }
    if kind.ends_with("Resource") {
        required(source, "name", &field, causes);
    } else {
        required(
            &source["metric"],
            "name",
            &format!("{field}.metric"),
            causes,
        );
    }
    if kind == "ContainerResource" {
        required(source, "container", &field, causes);
    }
    if kind == "Object" {
        let field = format!("{field}.describedObject");
        validate_reference(&source["describedObject"], &field, causes);
    }
    let possible: &[&str] = match kind {
        "Pods" => &["averageValue"],
        "External" | "Object" => &["averageValue", "value"],
        _ => &["averageUtilization", "averageValue"],
    };
    validate_target(
        &source["target"],
        &format!("{field}.target"),
        possible,
        causes,
    );
    let count = possible
        .iter()
        .filter(|key| !source["target"][**key].is_null())
        .count();
    if count > 1 && kind != "Object" {
        let detail = format!("may not set both {}", possible.join(" and "));
        causes.push(Cause::forbidden(format!("{field}.target"), &detail));
    }
}

fn validate_target(target: &Value, field: &str, possible: &[&str], causes: &mut Vec<Cause>) {
    let types = ["AverageValue", "Utilization", "Value"];
    required(target, "type", field, causes);
    one_of(target, &["type"], &format!("{field}.type"), &types, causes);
    if possible.iter().all(|key| target[*key].is_null()) {
        let detail = format!("must set {}", possible.join(" or "));
        causes.push(Cause::required(format!("{field}.{}", possible[0]), &detail));
    }
    for key in ["averageUtilization", "averageValue", "value"] {
        let amount = &target[key];
        if !amount.is_null() && quantity(amount).is_none_or(|amount| amount <= 0.0) {
            let detail = "must be positive";
            causes.push(Cause::invalid(format!("{field}.{key}"), amount, detail));
        }
    }
}

fn validate_rules(rules: &Value, field: &str, causes: &mut Vec<Cause>) {
    let mut range = |value: &Value, field: String, least: i64, most: i64| {
        if value
            .as_i64()
            .is_some_and(|number| !(least..=most).contains(&number))
        {
            let detail = format!("must be between {least} and {most}");
            causes.push(Cause::invalid(field, value, &detail));
        }
    };
    let window = "stabilizationWindowSeconds";
    range(&rules[window], format!("{field}.{window}"), 0, MAX_WINDOW);
    for (index, policy) in items(&rules["policies"]).iter().enumerate() {
        let field = |key: &str| format!("{field}.policies[{index}].{key}");
        range(&policy["value"], field("value"), 1, i32::MAX.into());
        let period = "periodSeconds";
        range(&policy[period], field(period), 1, MAX_PERIOD);
    }
    for (index, policy) in items(&rules["policies"]).iter().enumerate() {
        let field = format!("{field}.policies[{index}].type");
        one_of(policy, &["type"], &field, &["Percent", "Pods"], causes);
    }
    if items(&rules["policies"]).is_empty() {
        let detail = "must specify at least one Policy";
        causes.push(Cause::required(format!("{field}.policies"), detail));
    }
    let policies = ["Disabled", "Max", "Min"];
    let select = format!("{field}.selectPolicy");
    one_of(rules, &["selectPolicy"], &select, &policies, causes);
    let tolerance = &rules["tolerance"];
    if !tolerance.is_null() && quantity(tolerance).is_none_or(|amount| amount < 0.0) {
        let detail = "must be greater than or equal to 0";
        causes.push(Cause::invalid(
            format!("{field}.tolerance"),
            tolerance,
            detail,
        ));
    }
}

/// The current and the wanted values for `kubectl get`.
pub(super) fn describe_metrics(autoscaler: &Value) -> String {
    const SHOWN: usize = 2;
    let current = items(at(autoscaler, &["status", "currentMetrics"]));
    let metrics = items(at(autoscaler, &["spec", "metrics"]));
    if metrics.is_empty() {
        return "<none>".to_owned();
    }
    let describe = |(index, metric): (usize, &Value)| {
        let kind = text(metric, &["type"]);
        let Some((_, key)) = SOURCES.iter().find(|(name, _)| *name == kind) else {
            return "<unknown type>".to_owned();
        };
        let target = &metric[*key]["target"];
        let current = current.get(index).map(|status| &status[*key]["current"]);
        let (field, unit) = ["averageUtilization", "averageValue", "value"]
            .into_iter()
            .find(|field| !target[*field].is_null())
            .map_or(("value", ""), |field| {
                (
                    field,
                    if field == "averageUtilization" {
                        "%"
                    } else {
                        ""
                    },
                )
            });
        let show = |value: Option<&Value>| match value.map(|value| &value[field]) {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Number(number)) => format!("{number}{unit}"),
            _ => "<unknown>".to_owned(),
        };
        let values = format!("{}/{}", show(current), show(Some(target)));
        if kind.ends_with("Resource") {
            format!("{}: {values}", text(metric, &[key, "name"]))
        } else if field == "averageValue" && kind != "Pods" {
            format!("{values} (avg)")
        } else {
            values
        }
    };
    let list: Vec<_> = metrics
        .iter()
        .enumerate()
        .take(SHOWN)
        .map(describe)
        .collect();
    let more = metrics.len().saturating_sub(SHOWN);
    let list = list.join(", ");
    if more > 0 {
        format!("{list} + {more} more...")
    } else {
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(spec: Value) -> Vec<String> {
        let mut object = json!({"spec": spec});
        set_defaults(&mut object);
        let mut causes = Vec::new();
        validate(&object, &mut causes);
        causes.into_iter().map(|cause| cause.field).collect()
    }

    fn metric(target: Value) -> Value {
        json!({
            "maxReplicas": 3,
            "scaleTargetRef": {"kind": "Deployment", "name": "web", "apiVersion": "apps/v1"},
            "metrics": [{"type": "Resource", "resource": {"name": "cpu", "target": target}}],
        })
    }

    #[test]
    fn autoscalers_get_defaults() {
        let mut object = json!({"spec": {
            "maxReplicas": 3,
            "behavior": {"scaleDown": {"selectPolicy": "Disabled"}},
        }});
        set_defaults(&mut object);
        let spec = &object["spec"];
        assert_eq!(spec["minReplicas"], 1);
        assert_eq!(
            spec["metrics"][0]["resource"]["target"]["averageUtilization"],
            80
        );
        let behavior = &spec["behavior"];
        assert_eq!(behavior["scaleUp"]["policies"][0]["value"], 4);
        assert_eq!(behavior["scaleDown"]["selectPolicy"], "Disabled");
        assert!(behavior["scaleDown"]["stabilizationWindowSeconds"].is_null());
        assert_eq!(
            rules(&object, "scaleDown")["stabilizationWindowSeconds"],
            300
        );
    }

    #[test]
    fn invalid_autoscalers_are_refused() {
        let good = json!({"type": "Utilization", "averageUtilization": 50});
        assert!(check(metric(good.clone())).is_empty());
        assert_eq!(
            check(json!({"minReplicas": 0})),
            [
                "spec.minReplicas",
                "spec.maxReplicas",
                "spec.scaleTargetRef.kind",
                "spec.scaleTargetRef.name"
            ]
        );
        let target = "spec.metrics[0].resource.target";
        assert_eq!(
            check(metric(json!({"type": "Utilization"}))),
            [format!("{target}.averageUtilization")]
        );
        assert_eq!(
            check(metric(json!({"type": "AverageValue", "averageValue": "0"}))),
            [format!("{target}.averageValue")]
        );
        let both = json!({"type": "Utilization", "averageUtilization": 5, "averageValue": "1"});
        assert_eq!(check(metric(both)), [target]);
        let mut spec = metric(good);
        spec["minReplicas"] = 5.into();
        spec["metrics"][0]["pods"] = json!({});
        spec["behavior"] = json!({"scaleUp": {
            "policies": [{"type": "Other", "value": 0, "periodSeconds": 1801}],
            "tolerance": "-1",
        }});
        let up = "spec.behavior.scaleUp";
        assert_eq!(
            check(spec),
            [
                "spec.maxReplicas".to_owned(),
                "spec.metrics[0].pods".to_owned(),
                format!("{up}.policies[0].value"),
                format!("{up}.policies[0].periodSeconds"),
                format!("{up}.policies[0].type"),
                format!("{up}.tolerance"),
            ]
        );
    }

    #[test]
    fn metrics_are_described_like_upstream() {
        let mut object = json!({"spec": metric(json!({"averageUtilization": 50}))});
        assert_eq!(describe_metrics(&object), "cpu: <unknown>/50%");
        object["status"]["currentMetrics"] =
            json!([{"type": "Resource", "resource": {"current": {"averageUtilization": 7}}}]);
        assert_eq!(describe_metrics(&object), "cpu: 7%/50%");
        let memory = json!({"type": "Resource", "resource": {
            "name": "memory",
            "target": {"averageValue": "1Gi"},
        }});
        let metrics = object["spec"]["metrics"].as_array_mut().expect("metrics");
        metrics.extend([memory.clone(), memory]);
        assert_eq!(
            describe_metrics(&object),
            "cpu: 7%/50%, memory: <unknown>/1Gi + 1 more..."
        );
    }
}
