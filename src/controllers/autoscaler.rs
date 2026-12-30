//! Changes the size of workloads depending on what their Pods use.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use super::custom_metrics::{self, Answers, Source};
use super::recorder::{EventKind, record, record_once};
use super::{Pass, condition, namespace, number, uid};
use crate::api::document::{at, format_time, is_deleting, items, name, parse_timestamp, text};
use crate::api::{
    ApiError, HORIZONTAL_POD_AUTOSCALERS, PODS, Part, PatchType, Resource, ScaleChange, Scope,
    matches_labels, parse_selector, quantity, quantity_text, replicas, scaling_rules, selector,
    selector_of,
};
use crate::usage::{Measurement, Meter};

const COMPONENT: &str = "horizontal-pod-autoscaler";
/// As often as there are new measurements.
const INTERVAL: Duration = Duration::seconds(15);
/// How long to wait for answers from other servers.
const ANSWER_PAUSE: Duration = Duration::seconds(1);
/// Evaluations are never this late while the server works.
const MAX_PAUSE: Duration = Duration::minutes(1);
/// Smaller differences to the target are ignored, unless an object has its own value.
const TOLERANCE: f64 = 0.1;
/// The CPU time that Pods need while they start says nothing about later.
const START_PERIOD: Duration = Duration::minutes(5);
/// A Pod that was not ready since this time after its start has never been ready.
const READY_DELAY: Duration = Duration::seconds(30);

type Changes = Vec<(OffsetDateTime, i64)>;

/// What happened recently to one autoscaler.
struct History {
    /// Nothing has to be done before this time, unless the object changes.
    next: OffsetDateTime,
    generation: i64,
    /// How many Pods would have been right.
    recommendations: Changes,
    /// How many Pods were added and removed.
    added: Changes,
    removed: Changes,
}

impl History {
    /// Whether the clock changed or the machine was suspended. Then the times say nothing about
    /// the present, so that everything starts again.
    fn is_outdated(&self, now: OffsetDateTime) -> bool {
        self.next > now + INTERVAL || self.next + MAX_PAUSE < now
    }
}

/// The memory of the autoscaler. It starts again with the server, as upstream.
#[derive(Clone)]
pub struct Autoscaling {
    meter: Arc<Meter>,
    history: Arc<Mutex<HashMap<String, History>>>,
    source: Option<Arc<dyn Source>>,
}

impl Autoscaling {
    pub fn new(meter: Arc<Meter>) -> Self {
        Self {
            meter,
            history: Arc::default(),
            source: None,
        }
    }

    /// Also use metrics from other servers.
    pub fn with_source(self, source: Arc<dyn Source>) -> Self {
        Self {
            source: Some(source),
            ..self
        }
    }
}

/// The result for one autoscaler.
struct Outcome {
    /// `None` if the numbers are not known. Then the size stays the same.
    replicas: Option<i64>,
    reason: String,
    metrics: Vec<Value>,
    conditions: Vec<[String; 4]>,
}

pub(super) fn reconcile(pass: &mut Pass, state: &Autoscaling) -> Result<(), ApiError> {
    let autoscalers = pass.list(&HORIZONTAL_POD_AUTOSCALERS)?;
    let mut history = state.history.lock().unwrap_or_else(PoisonError::into_inner);
    if autoscalers.is_empty() {
        history.clear();
        return Ok(());
    }
    let known: HashSet<_> = autoscalers.iter().map(uid).collect();
    history.retain(|uid, _| known.contains(uid.as_str()));
    let due: Vec<_> = autoscalers
        .iter()
        .filter(|autoscaler| !is_deleting(autoscaler))
        .filter(|autoscaler| {
            let generation = number(autoscaler, &["metadata", "generation"]);
            match history.get(uid(autoscaler)) {
                Some(own)
                    if own.next > pass.now
                        && !own.is_outdated(pass.now)
                        && own.generation == generation =>
                {
                    pass.wake_at(own.next);
                    false
                }
                _ => true,
            }
        })
        .collect();
    if due.is_empty() {
        return Ok(());
    }
    let pods = pass.list(&PODS)?;
    let latest = state.meter.latest(pass.now);
    let selectors: Vec<_> = autoscalers
        .iter()
        .map(|autoscaler| {
            let (scope, target) = find_target(pass, autoscaler).ok()?;
            scale_selector(scope.resource, &target)
        })
        .collect();
    for autoscaler in due {
        if let Some(own) = history.get(uid(autoscaler))
            && own.is_outdated(pass.now)
        {
            history.remove(uid(autoscaler));
        }
        let own = history
            .entry(uid(autoscaler).to_owned())
            .or_insert_with(|| History {
                next: pass.now,
                generation: 0,
                recommendations: Vec::new(),
                added: Vec::new(),
                removed: Vec::new(),
            });
        let selector = autoscalers
            .iter()
            .position(|other| uid(other) == uid(autoscaler));
        let selector = selector.and_then(|index| selectors[index].as_ref());
        let answers = custom_metrics::collect(
            state.source.as_deref(),
            &pass.registry.types(),
            autoscaler,
            selector.unwrap_or(&Value::Null),
        );
        let Some(answers) = answers else {
            own.next = pass.now + ANSWER_PAUSE;
            own.generation = number(autoscaler, &["metadata", "generation"]);
            pass.wake_at(own.next);
            continue;
        };
        own.next = pass.now + INTERVAL;
        own.generation = number(autoscaler, &["metadata", "generation"]);
        pass.wake_at(own.next);
        let others = autoscalers.iter().zip(&selectors).filter(|(other, _)| {
            uid(other) != uid(autoscaler) && namespace(other) == namespace(autoscaler)
        });
        let others: Vec<_> = others
            .filter_map(|(other, selector)| Some((name(other), selector.as_ref()?)))
            .collect();
        let numbers = Numbers {
            latest: latest.as_deref(),
            answers,
        };
        let result = reconcile_one(pass, autoscaler, &pods, &others, &numbers, own);
        pass.check(autoscaler, result);
    }
    Ok(())
}

/// The selector for the Pods of a workload. Custom types have it as a text.
fn scale_selector(resource: &Resource, target: &Value) -> Option<Value> {
    if resource.is_custom() {
        parse_selector(&selector(resource, target)).ok()
    } else {
        Some(selector_of(target).into_owned())
    }
}

/// The workload that an autoscaler changes.
fn find_target(pass: &Pass, autoscaler: &Value) -> Result<(Scope, Value), String> {
    let reference = at(autoscaler, &["spec", "scaleTargetRef"]);
    let version = text(reference, &["apiVersion"]);
    let group = version.split_once('/').map_or("", |(group, _)| group);
    let types = pass.registry.types();
    let kind = text(reference, &["kind"]);
    // Clients also refer to versions that no longer exist.
    let resource = types
        .find_kind(version, kind)
        .or_else(|| {
            let mut all = types.stored().into_iter();
            all.find(|resource| resource.kind == kind && resource.group == group)
        })
        .filter(|resource| resource.is_scalable())
        .ok_or_else(|| format!("no scalable type {kind:?} exists in group {group:?}"))?;
    let scope = Scope {
        resource,
        namespace: Some(namespace(autoscaler).to_owned()),
    };
    let target = pass.registry.get(&scope, text(reference, &["name"]));
    target
        .map(|target| (scope, target))
        .map_err(|error| error.message)
}

fn reconcile_one(
    pass: &mut Pass,
    autoscaler: &Value,
    pods: &[Value],
    others: &[(&str, &Value)],
    numbers: &Numbers,
    history: &mut History,
) -> Result<(), ApiError> {
    let warn = |reason: &str, message: &str| {
        let kind = EventKind::Warning;
        record_once(pass.registry, autoscaler, COMPONENT, kind, reason, message);
    };
    let entry = |kind: &str, status: &str, reason: &str, message: &str| {
        [kind, status, reason, message].map(str::to_owned)
    };
    let (scope, target) = match find_target(pass, autoscaler) {
        Ok(found) => found,
        Err(error) => {
            warn("FailedGetScale", &error);
            let message =
                format!("the HPA controller was unable to get the target's current scale: {error}");
            let failed = entry("AbleToScale", "False", "FailedGetScale", &message);
            let status = json!({"conditions": conditions(autoscaler, vec![failed], pass.now)});
            return write(pass, autoscaler, status);
        }
    };
    let sizes = replicas(scope.resource, &target);
    let [current, _] = sizes;
    if history.recommendations.is_empty() {
        // After a start, the size should not shrink before there are enough measurements.
        history.recommendations.push((pass.now, current));
    }
    let spec = at(autoscaler, &["spec"]);
    let (least, most) = (
        number(spec, &["minReplicas"]),
        number(spec, &["maxReplicas"]),
    );
    let mut outcome = if current == 0 {
        let message = "scaling is disabled since the replica count of the target is zero";
        Outcome {
            replicas: None,
            reason: String::new(),
            metrics: Vec::new(),
            conditions: vec![entry("ScalingActive", "False", "ScalingDisabled", message)],
        }
    } else if current > most || current < least {
        let (replicas, limit) = if current > most {
            (most, "above Spec.MaxReplicas")
        } else {
            (least, "below Spec.MinReplicas")
        };
        Outcome {
            replicas: Some(replicas),
            reason: format!("Current number of replicas {limit}"),
            metrics: Vec::new(),
            conditions: Vec::new(),
        }
    } else {
        let selector = scale_selector(scope.resource, &target).unwrap_or_default();
        let own: Vec<_> = pods
            .iter()
            .filter(|pod| namespace(pod) == namespace(autoscaler))
            .filter(|pod| matches(&selector, pod))
            .collect();
        let rival = others
            .iter()
            .find(|(_, selector)| own.iter().any(|pod| matches(selector, pod)));
        if let Some((rival, _)) = rival {
            let message = format!("the pods are also controlled by the HPA {rival:?}");
            warn("AmbiguousSelector", &message);
            Outcome {
                replicas: None,
                reason: String::new(),
                metrics: Vec::new(),
                conditions: vec![entry(
                    "ScalingActive",
                    "False",
                    "AmbiguousSelector",
                    &message,
                )],
            }
        } else {
            let mut outcome = evaluate(autoscaler, sizes, &own, numbers, pass.now, &warn);
            if let Some(wanted) = outcome.replicas {
                let limits = (current, least, most);
                let (replicas, mut conditions) =
                    limit(autoscaler, wanted, limits, history, pass.now);
                outcome.replicas = Some(replicas);
                outcome.conditions.append(&mut conditions);
            }
            outcome
        }
    };
    if !outcome.conditions.iter().any(|own| own[0] == "AbleToScale") {
        let message = "the HPA controller was able to get the target's current scale";
        let found = entry("AbleToScale", "True", "SucceededGetScale", message);
        outcome.conditions.insert(0, found);
    }

    let mut status = json!({
        "observedGeneration": autoscaler["metadata"]["generation"],
        "currentReplicas": current,
        "desiredReplicas": outcome.replicas.unwrap_or(match current {
            0 => 0,
            _ => number(autoscaler, &["status", "desiredReplicas"]),
        }),
        "currentMetrics": outcome.metrics,
    });
    if let Some(wanted) = outcome.replicas.filter(|wanted| *wanted != current) {
        let change = json!({"spec": {"replicas": wanted}});
        let change = ScaleChange::Patch(PatchType::Merge, &change);
        let result = pass
            .registry
            .change_scale(&scope, name(&target), &change, &|_, _| Ok(()));
        let reason = &outcome.reason;
        let able = if let Err(error) = result {
            let message = format!(
                "New size: {wanted}; reason: {reason}; error: {}",
                error.message
            );
            warn("FailedRescale", &message);
            status["desiredReplicas"] = current.into();
            let message = format!(
                "the HPA controller was unable to update the target scale: {}",
                error.message
            );
            entry("AbleToScale", "False", "FailedUpdateScale", &message)
        } else {
            let message = format!("New size: {wanted}; reason: {reason}");
            let kind = EventKind::Normal;
            let event = "SuccessfulRescale";
            record(pass.registry, autoscaler, COMPONENT, kind, event, &message);
            if wanted > current {
                history.added.push((pass.now, wanted - current));
            } else {
                history.removed.push((pass.now, current - wanted));
            }
            status["lastScaleTime"] = format_time(pass.now).into();
            let message =
                format!("the HPA controller was able to update the target scale to {wanted}");
            entry("AbleToScale", "True", "SucceededRescale", &message)
        };
        for own in &mut outcome.conditions {
            if own[0] == "AbleToScale" {
                own.clone_from(&able);
            }
        }
    }
    status["conditions"] = conditions(autoscaler, outcome.conditions, pass.now);
    write(pass, autoscaler, status)
}

fn matches(selector: &Value, pod: &Value) -> bool {
    matches_labels(selector, at(pod, &["metadata", "labels"])).unwrap_or(false)
}

/// Write the status if something changed.
fn write(pass: &Pass, autoscaler: &Value, status: Value) -> Result<(), ApiError> {
    let old = &autoscaler["status"];
    let changes = status.as_object().into_iter().flatten();
    if changes.into_iter().all(|(key, value)| old[key] == *value) {
        return Ok(());
    }
    let resource = &HORIZONTAL_POD_AUTOSCALERS;
    pass.patch(
        resource,
        autoscaler,
        Part::Status,
        json!({"status": status}),
    )?;
    Ok(())
}

/// Replace conditions. Those that were not evaluated stay as they are.
fn conditions(autoscaler: &Value, new: Vec<[String; 4]>, now: OffsetDateTime) -> Value {
    let mut all = items(at(autoscaler, &["status", "conditions"])).to_vec();
    for [kind, status, reason, message] in new {
        let since = condition(autoscaler, &kind)
            .filter(|old| old["status"] == status.as_str())
            .map_or_else(
                || json!(format_time(now)),
                |old| old["lastTransitionTime"].clone(),
            );
        let entry = json!({
            "type": kind,
            "status": status,
            "reason": reason,
            "message": message,
            "lastTransitionTime": since,
        });
        match all.iter_mut().find(|old| old["type"] == entry["type"]) {
            Some(old) => *old = entry,
            None => all.push(entry),
        }
    }
    all.into()
}

/// What is known about the metrics.
struct Numbers<'a> {
    /// What this server measured.
    latest: Option<&'a Measurement>,
    /// What other servers said.
    answers: Answers,
}

/// Calculate the size that fits to all metrics.
fn evaluate(
    autoscaler: &Value,
    sizes: [i64; 2],
    pods: &[&Value],
    numbers: &Numbers,
    now: OffsetDateTime,
    warn: &dyn Fn(&str, &str),
) -> Outcome {
    let mut best: Option<(i64, String)> = None;
    let mut failure = None;
    let mut statuses = Vec::new();
    let [current, _] = sizes;
    let range = tolerated(autoscaler);
    let metrics = items(at(autoscaler, &["spec", "metrics"]));
    for (index, metric) in metrics.iter().enumerate() {
        let kind = text(metric, &["type"]);
        let result = match (kind, numbers.answers.get(&index)) {
            ("Resource", _) => {
                let metric = &metric["resource"];
                evaluate_resource(autoscaler, metric, current, pods, numbers.latest, now)
            }
            ("ContainerResource", _) => {
                let metric = &metric["containerResource"];
                evaluate_resource(autoscaler, metric, current, pods, numbers.latest, now)
            }
            ("Pods", Some(Ok(answer))) => {
                let found = custom_metrics::of_pods(answer);
                let usage = pods.iter();
                let usage = usage.filter_map(|pod| Some((uid(pod), *found.get(name(pod))?)));
                let target = &metric["pods"]["target"];
                propose(autoscaler, target, current, pods, usage.collect(), None)
            }
            ("External" | "Object", Some(Ok(answer))) => {
                let is_tolerated = |ratio: f64| range.contains(&ratio);
                custom_metrics::evaluate(metric, answer, sizes, pods, is_tolerated)
            }
            (_, Some(Err(error))) => Err(error.clone()),
            _ => Err("the metric is not known".to_owned()),
        };
        let is_own = kind.ends_with("Resource");
        let result = result.map_err(|error| match is_own {
            true => error,
            false => format!(
                "unable to get {}: {error}",
                custom_metrics::describe(metric)
            ),
        });
        match result {
            Ok((replicas, value)) => {
                let mut key = kind.to_owned();
                key[..1].make_ascii_lowercase();
                let source = &metric[&key];
                let mut status = if is_own {
                    json!({"name": source["name"], "current": value})
                } else {
                    json!({"metric": source["metric"], "current": value})
                };
                if kind == "Object" {
                    status["describedObject"] = source["describedObject"].clone();
                }
                if kind == "ContainerResource" {
                    status["container"] = source["container"].clone();
                }
                statuses.push(json!({"type": kind, key: status}));
                if best.as_ref().is_none_or(|(best, _)| replicas > *best) {
                    let name = text(source, &["name"]);
                    let description = match (&value["averageUtilization"], kind) {
                        _ if !is_own => custom_metrics::describe(metric),
                        (Value::Null, _) => format!("{name} resource"),
                        (_, "Resource") => {
                            format!("{name} resource utilization (percentage of request)")
                        }
                        _ => {
                            format!("{name} container resource utilization (percentage of request)")
                        }
                    };
                    best = Some((replicas, description));
                }
            }
            Err(error) => {
                let reason = format!("FailedGet{kind}Metric");
                warn(&reason, &error);
                failure.get_or_insert((reason, error));
                // Entries belong to the metric at the same position.
                statuses.push(json!({"type": ""}));
            }
        }
    }
    let entry = |status: &str, reason: &str, message: String| {
        vec![[
            "ScalingActive".to_owned(),
            status.to_owned(),
            reason.to_owned(),
            message,
        ]]
    };
    // If a metric is missing, the workload must not shrink. That metric could be the reason for its
    // size.
    let usable = best.filter(|(replicas, _)| failure.is_none() || *replicas >= current);
    let Some((replicas, metric)) = usable else {
        let (reason, error) = failure.unwrap_or_default();
        let message = format!("the HPA was unable to compute the replica count: {error}");
        return Outcome {
            replicas: None,
            reason: String::new(),
            metrics: statuses,
            conditions: entry("False", &reason, message),
        };
    };
    let message =
        format!("the HPA was able to successfully calculate a replica count from {metric}");
    Outcome {
        replicas: Some(replicas),
        reason: if replicas > current {
            format!("{metric} above target")
        } else {
            "All metrics below target".to_owned()
        },
        metrics: statuses,
        conditions: entry("True", "ValidMetricFound", message),
    }
}

/// Which changes of a ratio do not matter.
fn tolerated(autoscaler: &Value) -> RangeInclusive<f64> {
    let tolerance = |direction: &str| {
        let own = at(autoscaler, &["spec", "behavior", direction, "tolerance"]);
        quantity(own).unwrap_or(TOLERANCE)
    };
    1.0 - tolerance("scaleDown")..=1.0 + tolerance("scaleUp")
}

/// A resource that containers use.
struct Used<'a> {
    resource: &'a str,
    container: Option<&'a str>,
    latest: Option<&'a Measurement>,
    now: OffsetDateTime,
}

/// Calculate the size for one resource. Also returns the current value.
#[allow(clippy::cast_precision_loss)]
fn evaluate_resource(
    autoscaler: &Value,
    metric: &Value,
    current: i64,
    pods: &[&Value],
    latest: Option<&Measurement>,
    now: OffsetDateTime,
) -> Result<(i64, Value), String> {
    let resource = text(metric, &["name"]);
    let container = metric["container"].as_str();
    let fail = |error: &str| {
        Err(format!(
            "unable to get metrics for resource {resource}: {error}"
        ))
    };
    if pods.is_empty() {
        return fail("no pods returned by selector while calculating replica count");
    }
    let mut usage: BTreeMap<&str, f64> = BTreeMap::new();
    for &pod in pods {
        let measured = latest.and_then(|latest| latest.pods.get(uid(pod)));
        let mut own = measured
            .into_iter()
            .flatten()
            .filter(|(name, _)| container.is_none_or(|container| container == name.as_str()))
            .map(|(_, usage)| match resource {
                "cpu" => Some(usage.cpu as f64 / 1e9),
                "memory" => Some(usage.memory as f64),
                _ => None,
            })
            .peekable();
        if own.peek().is_some()
            && let Some(sum) = own.sum::<Option<f64>>()
        {
            usage.insert(uid(pod), sum);
        }
    }
    if usage.is_empty() {
        return fail("no metrics returned from resource metrics API");
    }
    let used = Used {
        resource,
        container,
        latest,
        now,
    };
    let target = &metric["target"];
    propose(autoscaler, target, current, pods, usage, Some(&used))
}

/// Calculate the size from the values of the Pods, by their UID.
#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn propose<'a>(
    autoscaler: &Value,
    target: &Value,
    current: i64,
    pods: &[&'a Value],
    mut usage: BTreeMap<&'a str, f64>,
    used: Option<&Used>,
) -> Result<(i64, Value), String> {
    let resource = used.map_or("", |used| used.resource);
    // From here on, all amounts are whole numbers of thousandths as in upstream. Otherwise the result
    // could be too high by one because of the way in which computers store fractions.
    for amount in usage.values_mut() {
        *amount = whole(*amount * 1000.0);
    }
    let is_starting = |pod: &Value| {
        let cpu = used.filter(|used| used.resource == "cpu");
        cpu.is_some_and(|used| {
            let mut latest = used.latest.into_iter();
            latest.any(|latest| is_starting(pod, latest, used.now))
        })
    };
    let mut ready = 0;
    let (mut unready, mut missing) = (Vec::new(), Vec::new());
    for pod in pods {
        let phase = text(pod, &["status", "phase"]);
        let id = uid(pod);
        if is_deleting(pod) || phase == "Failed" {
            usage.remove(id);
        } else if phase == "Pending" || phase.is_empty() {
            usage.remove(id);
            unready.push(id);
        } else if !usage.contains_key(id) {
            missing.push(id);
        } else if is_starting(pod) {
            usage.remove(id);
            unready.push(id);
        } else {
            ready += 1;
        }
    }
    if usage.is_empty() {
        return Err("did not receive metrics for targeted pods (pods might be unready)".to_owned());
    }

    // Either a share of what the Pods request, or an amount for each.
    let share = target["averageUtilization"].as_f64();
    let goal = share
        .or_else(|| milli(&target["averageValue"]))
        .filter(|goal| *goal > 0.0)
        .ok_or("neither an average utilization nor an average value is set as a target")?;
    let mut requests = BTreeMap::new();
    if let Some(used) = used.filter(|_| share.is_some()) {
        for &pod in pods {
            let requested = requested(pod, resource, used.container)?;
            requests.insert(uid(pod), whole(requested * 1000.0));
        }
    }
    let measure = |usage: &BTreeMap<&str, f64>| {
        let sum: f64 = usage.values().sum();
        if share.is_none() {
            return Ok((sum / usage.len() as f64).floor());
        }
        let requested: f64 = usage.keys().filter_map(|id| requests.get(id)).sum();
        if requested <= 0.0 {
            return Err("the pods do not request this resource");
        }
        Ok((sum * 100.0 / requested).floor())
    };
    let found = measure(&usage)?;
    let average = (usage.values().sum::<f64>() / usage.len() as f64).floor() / 1000.0;
    let amount = if resource == "memory" {
        quantity_text(resource, average.floor())
    } else {
        quantity_text(resource, average)
    };
    let mut value = json!({"averageValue": amount});
    if share.is_some() {
        value["averageUtilization"] = (found as i64).into();
    }

    let range = tolerated(autoscaler);
    let ratio = found / goal;
    let grows_unready = !unready.is_empty() && ratio > 1.0;
    if missing.is_empty() && !grows_unready {
        let wanted = (ratio * f64::from(ready)).ceil() as i64;
        let wanted = if range.contains(&ratio) {
            current
        } else {
            wanted
        };
        return Ok((wanted, value));
    }
    // Assume that unknown Pods would weaken the change.
    let missing = missing
        .into_iter()
        .filter(|_| (ratio - 1.0).abs() > f64::EPSILON);
    for id in missing {
        let assumed = match requests.get(id) {
            _ if ratio > 1.0 => 0.0,
            Some(request) => (request * goal.max(100.0) / 100.0).floor(),
            None => goal,
        };
        usage.insert(id, assumed);
    }
    if grows_unready {
        usage.extend(unready.into_iter().map(|id| (id, 0.0)));
    }
    let new = measure(&usage)? / goal;
    let wanted = (new * usage.len() as f64).ceil() as i64;
    let has_turned = (ratio < 1.0 && new > 1.0) || (ratio > 1.0 && new < 1.0);
    let is_opposite = (new < 1.0 && wanted > current) || (new > 1.0 && wanted < current);
    if range.contains(&new) || has_turned || is_opposite {
        return Ok((current, value));
    }
    Ok((wanted, value))
}

/// Round an amount up, except if the difference only comes from an earlier calculation.
fn whole(amount: f64) -> f64 {
    let near = amount.round();
    if (amount - near).abs() <= near.abs() * 1e-12 + 1e-9 {
        near
    } else {
        amount.ceil()
    }
}

/// Read a quantity as a whole number of thousandths.
pub(super) fn milli(value: &Value) -> Option<f64> {
    quantity(value).map(|amount| whole(amount * 1000.0))
}

/// Whether the CPU time of a Pod is not typical yet.
fn is_starting(pod: &Value, latest: &Measurement, now: OffsetDateTime) -> bool {
    let start = parse_timestamp(text(pod, &["status", "startTime"]));
    let (Some(start), Some(ready)) = (start, condition(pod, "Ready")) else {
        return true;
    };
    let is_unready = ready["status"] == "False";
    let since = parse_timestamp(text(ready, &["lastTransitionTime"]));
    let since = since.unwrap_or(OffsetDateTime::UNIX_EPOCH);
    if start + START_PERIOD > now {
        is_unready || latest.time < since + latest.window
    } else {
        is_unready && start + READY_DELAY > since
    }
}

/// How much of a resource a Pod or one of its containers requests.
fn requested(pod: &Value, resource: &str, container: Option<&str>) -> Result<f64, String> {
    let amount = |owner: &Value| quantity(at(owner, &["resources", "requests", resource]));
    let spec = &pod["spec"];
    let of_pod = at(spec, &["resources", "requests"]);
    if container.is_none() && of_pod.as_object().is_some_and(|own| !own.is_empty()) {
        return amount(spec).ok_or_else(|| {
            format!(
                "missing pod-level request for {resource} in Pod {}",
                name(pod)
            )
        });
    }
    let sidecars = items(&spec["initContainers"])
        .iter()
        .filter(|container| container["restartPolicy"] == "Always");
    let mut sum = None;
    for entry in items(&spec["containers"]).iter().chain(sidecars) {
        let own = text(entry, &["name"]);
        if container.is_none_or(|container| container == own) {
            let missing = || {
                format!(
                    "missing request for {resource} in container {own} of Pod {}",
                    name(pod)
                )
            };
            *sum.get_or_insert(0.0) += amount(entry).ok_or_else(missing)?;
        }
    }
    sum.ok_or_else(|| {
        let container = container.unwrap_or_default();
        format!("container {container} not found in Pod {}", name(pod))
    })
}

/// Apply the rules of the autoscaler to the size that the metrics ask for.
fn limit(
    autoscaler: &Value,
    wanted: i64,
    (current, least, most): (i64, i64, i64),
    history: &mut History,
    now: OffsetDateTime,
) -> (i64, Vec<[String; 4]>) {
    let up = scaling_rules(autoscaler, "scaleUp");
    let down = scaling_rules(autoscaler, "scaleDown");
    let window = |rules: &Value| Duration::seconds(number(rules, &["stabilizationWindowSeconds"]));
    let (up_window, down_window) = (window(&up), window(&down));

    let recent = |window: Duration| {
        let recommendations = history.recommendations.iter();
        recommendations
            .filter(move |(time, _)| *time > now - window)
            .map(|(_, replicas)| *replicas)
    };
    let low = recent(up_window).fold(wanted, i64::min);
    let high = recent(down_window).fold(wanted, i64::max);
    let stable = current.max(low).min(high);
    let longest = up_window.max(down_window);
    history
        .recommendations
        .retain(|(time, _)| *time > now - longest);
    history.recommendations.push((now, wanted));

    let entry = |kind: &str, is_true: bool, reason: &str, message: &str| {
        let status = if is_true { "True" } else { "False" };
        [kind, status, reason, message].map(str::to_owned)
    };
    let able = if stable == wanted {
        let message = "recommended size matches current size";
        entry("AbleToScale", true, "ReadyForNewScale", message)
    } else if wanted >= current {
        let message = "recent recommendations were lower than current one, applying the lowest \
                       recent recommendation";
        entry("AbleToScale", true, "ScaleUpStabilized", message)
    } else {
        let message = "recent recommendations were higher than current one, applying the highest \
                       recent recommendation";
        entry("AbleToScale", true, "ScaleDownStabilized", message)
    };

    // The longest period of a policy is half an hour.
    for changes in [&mut history.added, &mut history.removed] {
        changes.retain(|(time, _)| *time > now - Duration::minutes(30));
    }
    let (replicas, reason, message) = if stable > current {
        let fastest = fastest(&up, true, current, history, now).max(current);
        if fastest < most {
            (
                stable.min(fastest),
                "ScaleUpLimit",
                "the desired replica count is increasing faster than the maximum scale rate",
            )
        } else {
            (
                stable.min(most),
                "TooManyReplicas",
                "the desired replica count is more than the maximum replica count",
            )
        }
    } else if stable < current {
        let fastest = fastest(&down, false, current, history, now).min(current);
        if fastest > least {
            (
                stable.max(fastest),
                "ScaleDownLimit",
                "the desired replica count is decreasing faster than the maximum scale rate",
            )
        } else {
            (
                stable.max(least),
                "TooFewReplicas",
                "the desired replica count is less than the minimum replica count",
            )
        }
    } else {
        (stable, "", "")
    };
    let limited = if replicas == stable {
        let message = "the desired count is within the acceptable range";
        entry("ScalingLimited", false, "DesiredWithinRange", message)
    } else {
        entry("ScalingLimited", true, reason, message)
    };
    (replicas, vec![able, limited])
}

/// The furthest size that the policies for one direction allow now.
fn fastest(
    rules: &Value,
    is_up: bool,
    current: i64,
    history: &History,
    now: OffsetDateTime,
) -> i64 {
    let select = text(rules, &["selectPolicy"]);
    if select == "Disabled" {
        return current;
    }
    let sizes = items(&rules["policies"]).iter().map(|policy| {
        let period = Duration::seconds(number(policy, &["periodSeconds"]));
        let recent = |changes: &Changes| -> i64 {
            let changes = changes.iter().filter(|(time, _)| *time > now - period);
            changes.map(|(_, count)| count).sum()
        };
        let start = current - recent(&history.added) + recent(&history.removed);
        let value = number(policy, &["value"]);
        match (text(policy, &["type"]) == "Percent", is_up) {
            // Rounded up, because small workloads could never grow otherwise.
            (true, true) => {
                let grown = start.saturating_mul(value.saturating_add(100));
                grown.saturating_add(99) / 100
            }
            (true, false) => start.saturating_mul((100 - value).max(0)) / 100,
            (false, true) => start.saturating_add(value),
            (false, false) => start - value,
        }
    });
    // The biggest change is the largest size when growing, and the smallest when shrinking.
    if is_up == (select != "Min") {
        sizes.max().unwrap_or(current)
    } else {
        sizes.min().unwrap_or(current)
    }
}
