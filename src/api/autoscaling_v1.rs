//! The first version of HorizontalPodAutoscalers, which only has a target for the usage of CPU.
//! Objects are stored in the second version. Like upstream, the first version keeps everything
//! else in annotations, so that clients that only know it do not lose what they cannot see.

use serde_json::{Map, Value, json};

use super::autoscaling;
use super::document::{items, set_default};
use super::error::Cause;
use super::validation::quantity;

pub(super) const VERSION: &str = "v1";
const API_VERSION: &str = "autoscaling/v1";
const STORED: &str = "autoscaling/v2";

const METRICS: &str = "autoscaling.alpha.kubernetes.io/metrics";
const CURRENT_METRICS: &str = "autoscaling.alpha.kubernetes.io/current-metrics";
const CONDITIONS: &str = "autoscaling.alpha.kubernetes.io/conditions";
const BEHAVIOR: &str = "autoscaling.alpha.kubernetes.io/behavior";
/// Annotations that only conversions write. Values from clients do not count.
const ROUND_TRIP: [&str; 6] = [
    METRICS,
    CURRENT_METRICS,
    CONDITIONS,
    BEHAVIOR,
    "autoscaling.alpha.kubernetes.io/scale-down-tolerance",
    "autoscaling.alpha.kubernetes.io/scale-up-tolerance",
];
/// The target when an autoscaler names none.
const DEFAULT_UTILIZATION: i64 = 80;

pub(super) fn set_defaults(autoscaler: &mut Value) {
    if let Some(spec) = autoscaler.get_mut("spec").filter(|spec| spec.is_object()) {
        set_default(spec, "minReplicas", 1);
    }
}

/// Checks the object as it would be stored, so that the messages name the fields of the second
/// version, as upstream.
pub(super) fn validate(autoscaler: &Value, causes: &mut Vec<Cause>) {
    autoscaling::validate(&to_stored(autoscaler.clone()), causes);
}

/// An object as it is stored, with the defaults of the second version.
pub(super) fn to_stored(autoscaler: Value) -> Value {
    let mut stored = to_v2(autoscaler);
    autoscaling::set_defaults(&mut stored);
    stored
}

/// An object in the first version, if it is in it, as the second version.
pub(super) fn as_stored(autoscaler: &Value) -> std::borrow::Cow<'_, Value> {
    if autoscaler["apiVersion"] == API_VERSION {
        std::borrow::Cow::Owned(to_v2(autoscaler.clone()))
    } else {
        std::borrow::Cow::Borrowed(autoscaler)
    }
}

fn to_v2(mut autoscaler: Value) -> Value {
    let kept = take_round_trip(&mut autoscaler);
    let parsed = |key: &str| {
        let text = kept.get(key).and_then(Value::as_str)?;
        serde_json::from_str::<Value>(text).ok()
    };
    autoscaler["apiVersion"] = STORED.into();
    if let Some(spec) = autoscaler.get_mut("spec").filter(|spec| spec.is_object()) {
        let mut metrics: Vec<Value> = match parsed(METRICS) {
            Some(Value::Array(others)) => others.iter().map(metric_spec_to_v2).collect(),
            _ => Vec::new(),
        };
        if let Some(utilization) = spec.as_object_mut().and_then(|spec| {
            spec.remove("targetCPUUtilizationPercentage")
                .filter(|value| !value.is_null())
        }) {
            metrics.push(cpu_target(utilization));
        }
        if metrics.is_empty() {
            metrics.push(cpu_target(DEFAULT_UTILIZATION.into()));
        }
        spec["metrics"] = metrics.into();
        if let Some(behavior) = parsed(BEHAVIOR).and_then(|behavior| behavior_to_v2(&behavior)) {
            spec["behavior"] = behavior;
        }
    }
    let current = match parsed(CURRENT_METRICS) {
        Some(Value::Array(all)) => Some(all.iter().map(metric_status_to_v2).collect()),
        _ => None,
    };
    let conditions = match parsed(CONDITIONS) {
        Some(Value::Array(conditions)) if !conditions.is_empty() => Some(conditions),
        _ => None,
    };
    let has_status = autoscaler["status"].is_object();
    if has_status || current.is_some() || conditions.is_some() {
        let status = &mut autoscaler["status"];
        if !status.is_object() {
            *status = json!({});
        }
        let utilization = status
            .as_object_mut()
            .and_then(|status| status.remove("currentCPUUtilizationPercentage"))
            .filter(|value| !value.is_null());
        let current: Vec<Value> = current.unwrap_or_else(|| {
            let current = utilization.map(|utilization| {
                json!({
                    "type": "Resource",
                    "resource": {"name": "cpu", "current": {"averageUtilization": utilization}},
                })
            });
            current.into_iter().collect()
        });
        if !current.is_empty() {
            status["currentMetrics"] = current.into();
        }
        if let Some(conditions) = conditions {
            status["conditions"] = conditions.into();
        }
    }
    autoscaler
}

/// An object of the second version in the first one.
pub(super) fn from_stored(mut autoscaler: Value) -> Value {
    take_round_trip(&mut autoscaler);
    autoscaler["apiVersion"] = API_VERSION.into();
    let mut kept = Map::new();
    if let Some(spec) = autoscaler.get_mut("spec").and_then(Value::as_object_mut) {
        let metrics = spec.remove("metrics").unwrap_or_default();
        let (cpu, others): (Vec<&Value>, Vec<&Value>) = items(&metrics)
            .iter()
            .partition(|metric| is_cpu_target(metric));
        if let Some(cpu) = cpu.first() {
            let utilization = cpu["resource"]["target"]["averageUtilization"].clone();
            spec.insert("targetCPUUtilizationPercentage".to_owned(), utilization);
        }
        if !others.is_empty() {
            let others: Vec<Value> = others.into_iter().map(metric_spec_to_v1).collect();
            kept.insert(METRICS.to_owned(), Value::Array(others));
        }
        if let Some(behavior) = spec.remove("behavior").filter(|value| !value.is_null()) {
            kept.insert(BEHAVIOR.to_owned(), behavior_to_annotation(&behavior));
        }
    }
    if let Some(status) = autoscaler.get_mut("status").and_then(Value::as_object_mut) {
        let current = status.remove("currentMetrics").unwrap_or_default();
        let current = items(&current);
        // The last one counts, as upstream.
        let utilization = current
            .iter()
            .filter(|metric| metric["type"] == "Resource" && metric["resource"]["name"] == "cpu")
            .map(|metric| &metric["resource"]["current"]["averageUtilization"])
            .rfind(|utilization| !utilization.is_null());
        if let Some(utilization) = utilization {
            let utilization = utilization.clone();
            status.insert("currentCPUUtilizationPercentage".to_owned(), utilization);
        }
        if !current.is_empty() {
            let current: Vec<Value> = current.iter().map(metric_status_to_v1).collect();
            kept.insert(CURRENT_METRICS.to_owned(), Value::Array(current));
        }
        let conditions = status.remove("conditions").unwrap_or_default();
        if !items(&conditions).is_empty() {
            kept.insert(CONDITIONS.to_owned(), conditions);
        }
    }
    if !kept.is_empty() {
        let metadata = &mut autoscaler["metadata"];
        if !metadata["annotations"].is_object() {
            metadata["annotations"] = json!({});
        }
        for (key, value) in kept {
            metadata["annotations"][key] = value.to_string().into();
        }
    }
    autoscaler
}

/// Remove the annotations of conversions, and return them.
pub(super) fn take_round_trip(autoscaler: &mut Value) -> Map<String, Value> {
    let mut kept = Map::new();
    let Some(metadata) = autoscaler
        .get_mut("metadata")
        .and_then(Value::as_object_mut)
    else {
        return kept;
    };
    let Some(annotations) = metadata
        .get_mut("annotations")
        .and_then(Value::as_object_mut)
    else {
        return kept;
    };
    for key in ROUND_TRIP {
        if let Some(value) = annotations.remove(key) {
            kept.insert(key.to_owned(), value);
        }
    }
    if annotations.is_empty() && !kept.is_empty() {
        metadata.remove("annotations");
    }
    kept
}

fn is_cpu_target(metric: &Value) -> bool {
    let resource = &metric["resource"];
    metric["type"] == "Resource"
        && resource["name"] == "cpu"
        && !resource["target"]["averageUtilization"].is_null()
}

fn cpu_target(utilization: Value) -> Value {
    json!({
        "type": "Resource",
        "resource": {
            "name": "cpu",
            "target": {"type": "Utilization", "averageUtilization": utilization},
        },
    })
}

/// An object with the fields that have a value.
fn object<const N: usize>(fields: [(&str, &Value); N]) -> Value {
    let fields = fields.into_iter().filter(|(_, value)| !value.is_null());
    Value::Object(
        fields
            .map(|(key, value)| (key.to_owned(), value.clone()))
            .collect(),
    )
}

/// Fields of the first version that are always written, as `0` if they are empty.
fn or_zero(value: &Value) -> Value {
    if value.is_null() {
        "0".into()
    } else {
        value.clone()
    }
}

fn or_empty(value: &Value) -> Value {
    if value.is_null() {
        "".into()
    } else {
        value.clone()
    }
}

fn is_zero(value: &Value) -> bool {
    quantity(value) == Some(0.0)
}

/// Each source of a metric, as both versions name it.
const SOURCES: [&str; 5] = [
    "object",
    "pods",
    "resource",
    "containerResource",
    "external",
];

fn each_source(metric: &Value, convert: fn(&str, &Value) -> Value) -> Value {
    let mut converted = json!({"type": or_empty(&metric["type"])});
    for key in SOURCES {
        let source = &metric[key];
        if source.is_object() {
            converted[key] = convert(key, source);
        }
    }
    converted
}

fn metric_spec_to_v1(metric: &Value) -> Value {
    each_source(metric, |key, source| {
        let (target, metric) = (&source["target"], &source["metric"]);
        match key {
            "object" => object([
                ("target", &source["describedObject"]),
                ("metricName", &or_empty(&metric["name"])),
                ("targetValue", &or_zero(&target["value"])),
                ("selector", &metric["selector"]),
                ("averageValue", &target["averageValue"]),
            ]),
            "pods" => object([
                ("metricName", &or_empty(&metric["name"])),
                ("targetAverageValue", &or_zero(&target["averageValue"])),
                ("selector", &metric["selector"]),
            ]),
            "external" => object([
                ("metricName", &or_empty(&metric["name"])),
                ("metricSelector", &metric["selector"]),
                ("targetValue", &target["value"]),
                ("targetAverageValue", &target["averageValue"]),
            ]),
            // Resources, and those of a container.
            _ => object([
                ("name", &or_empty(&source["name"])),
                ("targetAverageUtilization", &target["averageUtilization"]),
                ("targetAverageValue", &target["averageValue"]),
                ("container", &source["container"]),
            ]),
        }
    })
}

fn metric_spec_to_v2(metric: &Value) -> Value {
    each_source(metric, |key, source| {
        let identifier = |name: &str, selector: &str| {
            object([
                ("name", &or_empty(&source[name])),
                ("selector", &source[selector]),
            ])
        };
        match key {
            "object" => {
                let average = &source["averageValue"];
                let value = or_zero(&source["targetValue"]);
                let target = if average.is_null() {
                    object([("type", &"Value".into()), ("value", &value)])
                } else {
                    // A zero value only remains because the first version always has one.
                    let value = if is_zero(&value) { Value::Null } else { value };
                    object([
                        ("type", &"AverageValue".into()),
                        ("value", &value),
                        ("averageValue", average),
                    ])
                };
                object([
                    ("describedObject", &source["target"]),
                    ("target", &target),
                    ("metric", &identifier("metricName", "selector")),
                ])
            }
            "pods" => {
                let average = or_zero(&source["targetAverageValue"]);
                let target = object([("type", &"AverageValue".into()), ("averageValue", &average)]);
                object([
                    ("metric", &identifier("metricName", "selector")),
                    ("target", &target),
                ])
            }
            "external" => {
                let value = &source["targetValue"];
                let kind = if value.is_null() {
                    "AverageValue"
                } else {
                    "Value"
                };
                let target = object([
                    ("type", &kind.into()),
                    ("value", value),
                    ("averageValue", &source["targetAverageValue"]),
                ]);
                object([
                    ("metric", &identifier("metricName", "metricSelector")),
                    ("target", &target),
                ])
            }
            _ => {
                let utilization = &source["targetAverageUtilization"];
                let kind = if utilization.is_null() {
                    "AverageValue"
                } else {
                    "Utilization"
                };
                let target = object([
                    ("type", &kind.into()),
                    ("averageValue", &source["targetAverageValue"]),
                    ("averageUtilization", utilization),
                ]);
                object([
                    ("name", &or_empty(&source["name"])),
                    ("target", &target),
                    ("container", &source["container"]),
                ])
            }
        }
    })
}

fn metric_status_to_v1(metric: &Value) -> Value {
    each_source(metric, |key, source| {
        let (current, metric) = (&source["current"], &source["metric"]);
        match key {
            "object" => object([
                ("target", &source["describedObject"]),
                ("metricName", &or_empty(&metric["name"])),
                ("currentValue", &or_zero(&current["value"])),
                ("selector", &metric["selector"]),
                ("averageValue", &current["averageValue"]),
            ]),
            "pods" => object([
                ("metricName", &or_empty(&metric["name"])),
                ("currentAverageValue", &or_zero(&current["averageValue"])),
                ("selector", &metric["selector"]),
            ]),
            "external" => object([
                ("metricName", &or_empty(&metric["name"])),
                ("metricSelector", &metric["selector"]),
                ("currentValue", &or_zero(&current["value"])),
                ("currentAverageValue", &current["averageValue"]),
            ]),
            _ => object([
                ("name", &or_empty(&source["name"])),
                ("currentAverageUtilization", &current["averageUtilization"]),
                ("currentAverageValue", &or_zero(&current["averageValue"])),
                ("container", &source["container"]),
            ]),
        }
    })
}

fn metric_status_to_v2(metric: &Value) -> Value {
    each_source(metric, |key, source| {
        let identifier = |name: &str, selector: &str| {
            object([
                ("name", &or_empty(&source[name])),
                ("selector", &source[selector]),
            ])
        };
        match key {
            "object" => {
                let current = object([
                    ("value", &or_zero(&source["currentValue"])),
                    ("averageValue", &source["averageValue"]),
                ]);
                object([
                    ("metric", &identifier("metricName", "selector")),
                    ("current", &current),
                    ("describedObject", &source["target"]),
                ])
            }
            "pods" => {
                let current = object([("averageValue", &or_zero(&source["currentAverageValue"]))]);
                object([
                    ("metric", &identifier("metricName", "selector")),
                    ("current", &current),
                ])
            }
            "external" => {
                let current = object([
                    ("value", &or_zero(&source["currentValue"])),
                    ("averageValue", &source["currentAverageValue"]),
                ]);
                object([
                    ("metric", &identifier("metricName", "metricSelector")),
                    ("current", &current),
                ])
            }
            _ => {
                let current = object([
                    ("averageValue", &or_zero(&source["currentAverageValue"])),
                    ("averageUtilization", &source["currentAverageUtilization"]),
                ]);
                object([
                    ("name", &or_empty(&source["name"])),
                    ("current", &current),
                    ("container", &source["container"]),
                ])
            }
        }
    })
}

/// Upstream writes the behavior with the names of the fields of its internal type, which readers
/// accept in any case.
const BEHAVIOR_FIELDS: [(&str, &str); 2] = [("scaleUp", "ScaleUp"), ("scaleDown", "ScaleDown")];
const RULE_FIELDS: [(&str, &str); 3] = [
    ("stabilizationWindowSeconds", "StabilizationWindowSeconds"),
    ("selectPolicy", "SelectPolicy"),
    ("tolerance", "Tolerance"),
];
const POLICY_FIELDS: [(&str, &str); 3] = [
    ("type", "Type"),
    ("value", "Value"),
    ("periodSeconds", "PeriodSeconds"),
];

/// A field as Go finds it: by its exact name, or else by the name in any case.
fn field<'a>(object: &'a Value, name: &str) -> &'a Value {
    let Some(fields) = object.as_object() else {
        return &Value::Null;
    };
    fields
        .get(name)
        .or_else(|| {
            let mut found = fields
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case(name));
            found.next().map(|(_, value)| value)
        })
        .unwrap_or(&Value::Null)
}

fn behavior_to_annotation(behavior: &Value) -> Value {
    let rules = |rules: &Value| {
        if !rules.is_object() {
            return Value::Null;
        }
        let mut written = Map::new();
        for (name, written_name) in RULE_FIELDS {
            written.insert(written_name.to_owned(), rules[name].clone());
        }
        let policies = rules["policies"].as_array().map(|policies| {
            let policies = policies.iter().map(|policy| {
                let fields = POLICY_FIELDS.iter();
                let fields =
                    fields.map(|(name, written)| ((*written).to_owned(), policy[name].clone()));
                Value::Object(fields.collect())
            });
            Value::Array(policies.collect())
        });
        written.insert("Policies".to_owned(), policies.unwrap_or_default());
        Value::Object(written)
    };
    let fields = BEHAVIOR_FIELDS.iter();
    let fields = fields.map(|(name, written)| ((*written).to_owned(), rules(&behavior[name])));
    Value::Object(fields.collect())
}

/// The behavior from its annotation. None if it says nothing.
fn behavior_to_v2(written: &Value) -> Option<Value> {
    let rules = |written: &Value| {
        let mut rules = Map::new();
        for (name, written_name) in RULE_FIELDS {
            let value = field(written, written_name);
            if !value.is_null() {
                rules.insert(name.to_owned(), value.clone());
            }
        }
        if let Some(policies) = field(written, "Policies").as_array() {
            let policies = policies.iter().map(|policy| {
                let fields = POLICY_FIELDS.iter();
                let fields = fields.map(|(name, written_name)| {
                    ((*name).to_owned(), field(policy, written_name).clone())
                });
                Value::Object(fields.filter(|(_, value)| !value.is_null()).collect())
            });
            rules.insert("policies".to_owned(), Value::Array(policies.collect()));
        }
        Value::Object(rules)
    };
    let mut behavior = Map::new();
    for (name, written_name) in BEHAVIOR_FIELDS {
        let written = field(written, written_name);
        if written.is_object() {
            behavior.insert(name.to_owned(), rules(written));
        }
    }
    (!behavior.is_empty()).then_some(Value::Object(behavior))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v1(spec: Value) -> Value {
        json!({
            "apiVersion": "autoscaling/v1",
            "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "a", "namespace": "n"},
            "spec": spec,
        })
    }

    #[test]
    fn autoscalers_without_a_target_scale_by_cpu() {
        let target = json!({"kind": "Deployment", "name": "d", "apiVersion": "apps/v1"});
        let stored = to_stored(v1(json!({"scaleTargetRef": target, "maxReplicas": 3})));
        assert_eq!(stored["apiVersion"], "autoscaling/v2");
        assert_eq!(stored["spec"]["metrics"], json!([cpu_target(80.into())]));
        assert_eq!(stored["spec"]["minReplicas"], 1);
        let shown = from_stored(stored);
        assert_eq!(shown["spec"]["targetCPUUtilizationPercentage"], 80);
        assert!(shown["metadata"]["annotations"].is_null(), "{shown}");
    }

    #[test]
    fn what_the_first_version_lacks_stays_in_annotations() {
        let pods = json!({
            "type": "Pods",
            "pods": {
                "metric": {"name": "requests"},
                "target": {"type": "AverageValue", "averageValue": "10"},
            },
        });
        let object = json!({
            "type": "Object",
            "object": {
                "describedObject": {"kind": "Service", "name": "s"},
                "metric": {"name": "hits"},
                "target": {"type": "AverageValue", "averageValue": "2"},
            },
        });
        let current = json!({
            "type": "Resource",
            "resource": {"name": "cpu", "current": {"averageUtilization": 40, "averageValue": "100m"}},
        });
        let condition = json!({"type": "AbleToScale", "status": "True", "reason": "Ready"});
        let behavior = json!({
            "scaleDown": {
                "stabilizationWindowSeconds": 60,
                "selectPolicy": "Min",
                "policies": [{"type": "Pods", "value": 1, "periodSeconds": 30}],
            },
        });
        let stored = json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "a", "annotations": {"own": "x", METRICS: "[]"}},
            "spec": {
                "scaleTargetRef": {"kind": "Deployment", "name": "d"},
                "minReplicas": 1,
                "maxReplicas": 5,
                "metrics": [pods, cpu_target(50.into()), object],
                "behavior": behavior,
            },
            "status": {
                "currentReplicas": 2,
                "desiredReplicas": 2,
                "currentMetrics": [current],
                "conditions": [condition],
            },
        });
        let shown = from_stored(stored.clone());
        assert_eq!(shown["spec"]["targetCPUUtilizationPercentage"], 50);
        assert_eq!(shown["status"]["currentCPUUtilizationPercentage"], 40);
        assert!(shown["spec"].get("metrics").is_none());
        let annotations = &shown["metadata"]["annotations"];
        assert_eq!(annotations["own"], "x");
        let others: Value = serde_json::from_str(annotations[METRICS].as_str().unwrap()).unwrap();
        assert_eq!(others[0]["pods"]["targetAverageValue"], "10");
        assert_eq!(others[1]["object"]["targetValue"], "0");
        let written: Value = serde_json::from_str(annotations[BEHAVIOR].as_str().unwrap()).unwrap();
        assert_eq!(written["ScaleDown"]["SelectPolicy"], "Min");
        assert_eq!(written["ScaleUp"], Value::Null);

        // Back to the stored version, with the CPU target after the others, as upstream.
        let again = to_v2(shown);
        let mut expected = stored;
        let metrics = expected["spec"]["metrics"].as_array_mut().unwrap();
        let cpu = metrics.remove(1);
        metrics.push(cpu);
        assert_eq!(again["metadata"]["annotations"], json!({"own": "x"}));
        assert_eq!(again["spec"], expected["spec"]);
        assert_eq!(again["status"], expected["status"]);
    }

    #[test]
    fn annotations_from_clients_do_not_count() {
        let mut object = v1(json!({"maxReplicas": 2, "targetCPUUtilizationPercentage": 30}));
        object["metadata"]["annotations"] = json!({METRICS: "not json", CONDITIONS: "[]"});
        let stored = to_v2(object);
        assert_eq!(stored["spec"]["metrics"], json!([cpu_target(30.into())]));
        assert!(stored["metadata"].get("annotations").is_none());
        assert!(stored.get("status").is_none());
    }

    #[test]
    fn behaviors_of_upstream_are_read() {
        let written = json!({
            "ScaleUp": null,
            "ScaleDown": {
                "StabilizationWindowSeconds": 30,
                "SelectPolicy": null,
                "Policies": [{"Type": "Percent", "Value": 10, "PeriodSeconds": 60}],
                "Tolerance": "50m",
            },
        });
        let behavior = behavior_to_v2(&written).unwrap();
        let expected = json!({
            "scaleDown": {
                "stabilizationWindowSeconds": 30,
                "tolerance": "50m",
                "policies": [{"type": "Percent", "value": 10, "periodSeconds": 60}],
            },
        });
        assert_eq!(behavior, expected);
        assert_eq!(behavior_to_v2(&json!({"ScaleUp": null})), None);
    }
}
