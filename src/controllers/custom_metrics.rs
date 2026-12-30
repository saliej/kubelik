//! Values for autoscaling that other servers know, such as the length of a queue.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use super::autoscaler::milli;
use super::is_ready;
use crate::api::document::{at, items, text};
use crate::api::{Types, format_selector, quantity, quantity_text};

pub(crate) const CUSTOM: &str = "custom.metrics.k8s.io";
pub(crate) const EXTERNAL: &str = "external.metrics.k8s.io";

/// Asks other servers about metrics.
pub trait Source: Send + Sync {
    /// The answer to a question, which is a path below the version of a group. `None` if it is not
    /// known yet. This must not wait, because one server that does not answer would stop all
    /// controllers.
    fn ask(&self, group: &str, path: &str) -> Option<Result<Value, String>>;
}

/// The answers that one autoscaler needs, by the position of the metric.
pub(super) type Answers = HashMap<usize, Result<Value, String>>;

/// Ask for all metrics of an autoscaler. `None` if there is no answer yet.
pub(super) fn collect(
    source: Option<&dyn Source>,
    types: &Types,
    autoscaler: &Value,
    pods: &Value,
) -> Option<Answers> {
    let mut answers = Answers::new();
    let mut is_complete = true;
    let metrics = items(at(autoscaler, &["spec", "metrics"]));
    for (index, metric) in metrics.iter().enumerate() {
        let namespace = text(autoscaler, &["metadata", "namespace"]);
        let Some((group, path)) = question(types, namespace, metric, pods) else {
            continue;
        };
        let answer = match (path, source) {
            (Err(error), _) => Some(Err(error)),
            (Ok(_), None) => Some(Err("this server does not run pods".to_owned())),
            (Ok(path), Some(source)) => source.ask(group, &path),
        };
        match answer {
            Some(answer) => {
                answers.insert(index, answer);
            }
            // The other questions can be answered in the meantime.
            None => is_complete = false,
        }
    }
    is_complete.then_some(answers)
}

/// The group and the path for a metric. `None` if this server measures it itself.
fn question(
    types: &Types,
    namespace: &str,
    metric: &Value,
    pods: &Value,
) -> Option<(&'static str, Result<String, String>)> {
    let kind = text(metric, &["type"]);
    let key = match kind {
        "External" => "external",
        "Object" => "object",
        "Pods" => "pods",
        _ => return None,
    };
    let source = &metric[key];
    let metric = escape(text(source, &["metric", "name"]));
    let labels = escape(&format_selector(&source["metric"]["selector"]));
    let query = |key: &str| match labels.as_str() {
        "" => String::new(),
        labels => format!("{key}={labels}"),
    };
    let root = format!("namespaces/{}", escape(namespace));
    match kind {
        "External" => {
            let path = format!("{root}/{metric}?{}", query("labelSelector"));
            Some((EXTERNAL, Ok(path)))
        }
        "Pods" => {
            let pods = escape(&format_selector(pods));
            let labels = query("&metricLabelSelector");
            let path = format!("{root}/pods/*/{metric}?labelSelector={pods}{labels}");
            Some((CUSTOM, Ok(path)))
        }
        _ => {
            let object = &source["describedObject"];
            let path = object_path(types, object).map(|object| {
                let labels = query("metricLabelSelector");
                format!("{root}/{object}/{metric}?{labels}")
            });
            Some((CUSTOM, path))
        }
    }
}

/// Where the metrics of an object are, for example `ingresses.networking.k8s.io/web`.
fn object_path(types: &Types, object: &Value) -> Result<String, String> {
    let (version, kind) = (text(object, &["apiVersion"]), text(object, &["kind"]));
    let group = version.split_once('/').map_or("", |(group, _)| group);
    if group.is_empty() && kind == "Namespace" {
        // Always the one of the autoscaler.
        return Ok("metrics".to_owned());
    }
    let mut stored = types.stored().into_iter();
    // Clients also refer to versions that no longer exist.
    let resource = stored
        .find(|resource| resource.kind == kind && resource.group == group)
        .ok_or_else(|| format!("no type {kind:?} exists in group {group:?}"))?;
    let name = escape(text(object, &["name"]));
    let plural = resource.plural;
    Ok(match group {
        "" => format!("{plural}/{name}"),
        group => format!("{plural}.{group}/{name}"),
    })
}

/// Write a text as part of a URL.
fn escape(text: &str) -> String {
    let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte);
    let mut escaped = String::new();
    for byte in text.bytes() {
        if is_plain(byte) {
            escaped.push(char::from(byte));
        } else {
            escaped.push_str(&format!("%{byte:02X}"));
        }
    }
    escaped
}

/// The values of the metric for each Pod, by the name of the Pod.
pub(super) fn of_pods(answer: &Value) -> BTreeMap<&str, f64> {
    let values = items(&answer["items"]).iter().filter_map(|entry| {
        let name = text(entry, &["describedObject", "name"]);
        Some((name, quantity(&entry["value"])?))
    });
    values.collect()
}

/// The size for one value that belongs to all Pods together, and the current value in the form of
/// the target. `sizes` are the wanted and the present number of Pods.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
pub(super) fn evaluate(
    metric: &Value,
    answer: &Value,
    sizes: [i64; 2],
    pods: &[&Value],
    is_tolerated: impl Fn(f64) -> bool,
) -> Result<(i64, Value), String> {
    let is_external = metric["type"] == "External";
    let source = &metric[if is_external { "external" } else { "object" }];
    let values = items(&answer["items"]).iter();
    let values: Vec<_> = values.map(|entry| milli(&entry["value"])).collect();
    if values.is_empty() || !is_external && values.len() != 1 {
        let count = values.len();
        return Err(format!("the server returned {count} values for the metric"));
    }
    let sum: Option<f64> = values.into_iter().sum();
    let sum = sum.ok_or("the server returned a value that is not a number")?;
    let target = &source["target"];
    let goal = |key: &str| milli(&target[key]).filter(|goal| *goal > 0.0);
    let by_average = match (goal("averageValue"), goal("value")) {
        (Some(_), Some(_)) => target["type"] == "AverageValue",
        (Some(_), None) => true,
        (None, _) => false,
    };
    let [wanted, present] = sizes;
    // Numbers that are too large become the largest one.
    let round = |size: f64| (size.ceil() as i64).clamp(0, i32::MAX.into());
    if by_average {
        let goal = goal("averageValue").unwrap_or(1.0);
        let present = present.max(1) as f64;
        let size = if is_tolerated(sum / (goal * present)) {
            present
        } else {
            sum / goal
        };
        let average = (sum / present).ceil() / 1000.0;
        let value = json!({"averageValue": quantity_text("", average)});
        return Ok((round(size), value));
    }
    let goal = goal("value").ok_or("neither a value nor an average value is set as a target")?;
    let ratio = sum / goal;
    let value = json!({"value": quantity_text("", sum / 1000.0)});
    if is_tolerated(ratio) {
        return Ok((wanted, value));
    }
    if pods.is_empty() {
        return Err("no pods returned by selector while calculating replica count".to_owned());
    }
    let is_counted = |pod: &&&Value| pod["status"]["phase"] == "Running" && is_ready(pod);
    let ready = pods.iter().filter(is_counted).count();
    Ok((round(ratio * ready as f64), value))
}

/// How to call a metric in messages.
pub(super) fn describe(metric: &Value) -> String {
    match text(metric, &["type"]) {
        "External" => {
            let metric = &metric["external"]["metric"];
            let selector = format_selector(&metric["selector"]);
            format!("external metric {}({selector})", name_of(metric))
        }
        "Object" => {
            let object = &metric["object"];
            let kind = text(object, &["describedObject", "kind"]);
            format!("{kind} metric {}", name_of(&object["metric"]))
        }
        _ => format!("pods metric {}", name_of(&metric["pods"]["metric"])),
    }
}

fn name_of(metric: &Value) -> &str {
    text(metric, &["name"])
}
