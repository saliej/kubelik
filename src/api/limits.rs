//! LimitRanges: defaults and limits for the resources of the containers in a namespace.

use serde_json::{Map, Value, json};

use super::document::{at, items, set_default, text};
use super::error::Cause;
use super::pod::{containers_mut, totals};
use super::validation::{quantity, quantity_text};

const KINDS: [&str; 3] = ["Container", "Pod", "PersistentVolumeClaim"];
const AMOUNTS: [&str; 5] = [
    "min",
    "max",
    "default",
    "defaultRequest",
    "maxLimitRequestRatio",
];
const ANNOTATION: &str = "kubernetes.io/limit-ranger";

pub(super) fn set_defaults(range: &mut Value) {
    let limits = range.pointer_mut("/spec/limits");
    let limits = limits.and_then(Value::as_array_mut);
    for limit in limits.into_iter().flatten() {
        if limit["type"] != "Container" {
            continue;
        }
        for (from, to) in [
            ("max", "default"),
            ("default", "defaultRequest"),
            ("min", "defaultRequest"),
        ] {
            let Some(amounts) = limit[from].as_object().cloned() else {
                continue;
            };
            set_default(limit, to, json!({}));
            for (resource, amount) in amounts {
                set_default(&mut limit[to], &resource, amount);
            }
        }
    }
}

pub(super) fn validate(range: &Value, causes: &mut Vec<Cause>) {
    let mut kinds = Vec::new();
    for (index, limit) in items(at(range, &["spec", "limits"])).iter().enumerate() {
        let field = format!("spec.limits[{index}]");
        let kind = text(limit, &["type"]);
        if kinds.contains(&kind) {
            causes.push(Cause::duplicate(format!("{field}.type"), kind));
        }
        kinds.push(kind);
        // Other types need the name of a group, and have no effect.
        if !KINDS.contains(&kind) && !kind.contains('/') {
            causes.push(Cause::unsupported(format!("{field}.type"), kind, &KINDS));
        }
        for key in AMOUNTS {
            for (resource, amount) in limit[key].as_object().into_iter().flatten() {
                let field = format!("{field}.{key}[{resource}]");
                let least = if key == "maxLimitRequestRatio" {
                    1.0
                } else {
                    0.0
                };
                if quantity(amount).is_none_or(|amount| amount < least) {
                    let detail = format!("must be a quantity of at least {least}");
                    causes.push(Cause::invalid(field, amount, &detail));
                } else if kind == "Pod" && key.starts_with("default") {
                    let detail = "may not be specified when `type` is 'Pod'";
                    causes.push(Cause::forbidden(field, detail));
                }
            }
        }
        // Each of these can be at most as large as the following ones.
        let order = ["min", "defaultRequest", "default", "max"];
        for (position, small) in order.iter().enumerate() {
            for large in &order[position + 1..] {
                for (resource, amount) in limit[*small].as_object().into_iter().flatten() {
                    let limit = quantity(&limit[*large][resource]);
                    if limit.is_some_and(|limit| quantity(amount) > Some(limit)) {
                        let field = format!("{field}.{small}[{resource}]");
                        let detail = format!("must be less than or equal to {large}");
                        causes.push(Cause::invalid(field, amount, &detail));
                    }
                }
            }
        }
    }
}

fn limits<'a>(ranges: &'a [Value], kind: &str) -> impl Iterator<Item = &'a Value> {
    let limits = ranges
        .iter()
        .flat_map(|range| items(at(range, &["spec", "limits"])));
    limits.filter(move |limit| limit["type"] == kind)
}

/// Give a new Pod the default amounts.
pub(super) fn apply(pod: &mut Value, ranges: &[Value]) {
    let mut changes = Vec::new();
    for limit in limits(ranges, "Container") {
        for (is_init, container) in containers_mut(pod) {
            let name = text(container, &["name"]).to_owned();
            for (key, defaults) in [("limits", "default"), ("requests", "defaultRequest")] {
                let mut added = Vec::new();
                for (resource, amount) in limit[defaults].as_object().into_iter().flatten() {
                    if !container["resources"][key][resource].is_null() {
                        continue;
                    }
                    set_default(container, "resources", json!({}));
                    set_default(&mut container["resources"], key, json!({}));
                    set_default(&mut container["resources"][key], resource, amount.clone());
                    added.push(resource.as_str());
                }
                if !added.is_empty() {
                    let (added, kind) = (added.join(", "), key.trim_end_matches('s'));
                    let init = if is_init { "init " } else { "" };
                    changes.push(format!("{added} {kind} for {init}container {name}"));
                }
            }
        }
    }
    if !changes.is_empty() {
        let message = format!("LimitRanger plugin set: {}", changes.join("; "));
        if let Some(metadata) = pod.get_mut("metadata") {
            set_default(metadata, "annotations", json!({}));
            metadata["annotations"][ANNOTATION] = message.into();
        }
    }
}

/// The error explains why a Pod is not allowed.
pub(super) fn check(pod: &Value, ranges: &[Value]) -> Result<(), String> {
    let mut problems = Vec::new();
    for limit in limits(ranges, "Container") {
        let containers = ["initContainers", "containers"].into_iter();
        for container in containers.flat_map(|list| items(at(pod, &["spec", list]))) {
            let get = |key: &str, resource: &str| quantity(&container["resources"][key][resource]);
            problems.extend(violations(limit, "Container", get));
        }
    }
    let (requests, all_limits) = (totals(pod, "requests"), totals(pod, "limits"));
    for limit in limits(ranges, "Pod") {
        let get = |key: &str, resource: &str| {
            let amounts = if key == "limits" {
                &all_limits
            } else {
                &requests
            };
            amounts.get(resource).copied()
        };
        problems.extend(violations(limit, "Pod", get));
    }
    summarize(&problems)
}

/// The error explains why a claim is not allowed.
pub(super) fn check_claim(claim: &Value, ranges: &[Value]) -> Result<(), String> {
    let kind = "PersistentVolumeClaim";
    let requests = at(claim, &["spec", "resources", "requests"]);
    // Claims have no limits, so that both bounds are about the request.
    let get = |key: &str, resource: &str| {
        (key == "requests")
            .then(|| requests.get(resource).and_then(quantity))
            .flatten()
    };
    let problems = limits(ranges, kind).flat_map(|limit| violations(limit, kind, get));
    summarize(&problems.collect::<Vec<_>>())
}

fn summarize(problems: &[String]) -> Result<(), String> {
    match problems {
        [] => Ok(()),
        [problem] => Err(problem.clone()),
        all => Err(format!("[{}]", all.join(", "))),
    }
}

/// Compare amounts with one limit. The messages are those of upstream.
fn violations(limit: &Value, kind: &str, get: impl Fn(&str, &str) -> Option<f64>) -> Vec<String> {
    let mut problems = Vec::new();
    let empty = Map::new();
    let entries = |key: &str| {
        let amounts = limit[key].as_object().unwrap_or(&empty).iter();
        amounts.filter_map(|(resource, amount)| {
            let shown = amount
                .as_str()
                .map_or_else(|| amount.to_string(), str::to_owned);
            Some((resource, quantity(amount)?, shown))
        })
    };
    for (key, word, missing) in [("min", "minimum", "request"), ("max", "maximum", "limit")] {
        for (resource, bound, shown) in entries(key) {
            let start = format!("{word} {resource} usage per {kind} is {shown}");
            let is_wrong = |amount: &f64| {
                if key == "min" {
                    *amount < bound
                } else {
                    *amount > bound
                }
            };
            let (request, most) = (get("requests", resource), get("limits", resource));
            // As upstream, the amount that the bound is about comes first. Claims only have
            // requests, which both bounds are about.
            let is_claim = kind == "PersistentVolumeClaim";
            let order = if key == "min" || is_claim {
                [("request", request), ("limit", most)]
            } else {
                [("limit", most), ("request", request)]
            };
            if order[0].1.is_none() {
                problems.push(format!("{start}.  No {missing} is specified"));
            } else if let Some((name, amount)) = order
                .iter()
                .find_map(|(name, amount)| Some((name, amount.filter(is_wrong)?)))
            {
                let amount = quantity_text(resource, amount);
                problems.push(format!("{start}, but {name} is {amount}"));
            }
        }
    }
    for (resource, bound, shown) in entries("maxLimitRequestRatio") {
        let start = format!("{resource} max limit to request ratio per {kind} is {shown}, but");
        let request = get("requests", resource).filter(|amount| *amount > 0.0);
        let most = get("limits", resource).filter(|amount| *amount > 0.0);
        match (request, most) {
            (None, _) => {
                problems.push(format!("{start} no request is specified or request is 0"));
            }
            (_, None) => problems.push(format!("{start} no limit is specified or limit is 0")),
            (Some(request), Some(most)) if most / request > bound => {
                let ratio = most / request;
                problems.push(format!("{start} provided ratio is {ratio:.6}"));
            }
            _ => {}
        }
    }
    problems
}
