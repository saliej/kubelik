//! ResourceQuotas: limits for everything in a namespace together.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use time::{Duration, OffsetDateTime};

use super::document::{at, items, name, parse_timestamp, text};
use super::error::Cause;
use super::pod::{qos_class, totals};
use super::resource::{RESOURCES, Resource};
use super::storage::requested;
use super::validation::{quantity, quantity_text};
use super::{
    ApiError, Filter, PERSISTENT_VOLUME_CLAIMS, PODS, RESOURCE_QUOTAS, Registry, SERVICES, Scope,
};

const SCOPES: [&str; 7] = [
    "Terminating",
    "NotTerminating",
    "BestEffort",
    "NotBestEffort",
    "PriorityClass",
    "CrossNamespacePodAffinity",
    "VolumeAttributesClass",
];
/// Resources of the core group that can be limited by their name alone.
const OBJECTS: [&str; 7] = [
    "configmaps",
    "persistentvolumeclaims",
    "pods",
    "replicationcontrollers",
    "resourcequotas",
    "secrets",
    "services",
];
/// Comes after the name of a StorageClass in resources that only count its claims.
const CLASS_SUFFIX: &str = ".storageclass.storage.k8s.io/";
/// If a quota limits these, every container has to specify them.
const COMPUTE: [&str; 4] = ["cpu", "memory", "limits.cpu", "limits.memory"];

/// How much of each resource something uses.
pub(crate) type Usage = BTreeMap<String, f64>;

pub(super) fn validate(quota: &Value, causes: &mut Vec<Cause>) {
    let spec = at(quota, &["spec"]);
    for (resource, amount) in spec["hard"].as_object().into_iter().flatten() {
        if quantity(amount).is_none_or(|amount| amount < 0.0) {
            let detail = "must be a quantity that is not negative";
            causes.push(Cause::invalid(
                format!("spec.hard[{resource}]"),
                amount,
                detail,
            ));
        }
    }
    let scopes = items(&spec["scopes"]);
    for (index, scope) in scopes.iter().enumerate() {
        let scope = scope.as_str().unwrap_or_default();
        if !SCOPES.contains(&scope) {
            let field = format!("spec.scopes[{index}]");
            causes.push(Cause::unsupported(field, scope, &SCOPES));
        }
    }
    for pair in [
        ["Terminating", "NotTerminating"],
        ["BestEffort", "NotBestEffort"],
    ] {
        if pair
            .iter()
            .all(|scope| scopes.iter().any(|other| other == scope))
        {
            let detail = "conflicting scopes";
            causes.push(Cause::invalid("spec.scopes", &spec["scopes"], detail));
        }
    }
    let expressions = items(at(spec, &["scopeSelector", "matchExpressions"]));
    for (index, expression) in expressions.iter().enumerate() {
        let field = format!("spec.scopeSelector.matchExpressions[{index}]");
        let scope = text(expression, &["scopeName"]);
        if !SCOPES.contains(&scope) {
            causes.push(Cause::unsupported(
                format!("{field}.scopeName"),
                scope,
                &SCOPES,
            ));
        }
        let operator = text(expression, &["operator"]);
        let needs_values = match operator {
            "In" | "NotIn" => true,
            "Exists" | "DoesNotExist" => false,
            _ => {
                let operators = ["In", "NotIn", "Exists", "DoesNotExist"];
                let field = format!("{field}.operator");
                causes.push(Cause::unsupported(field, operator, &operators));
                continue;
            }
        };
        if needs_values == items(&expression["values"]).is_empty() {
            let detail = if needs_values {
                "must be specified for this operator"
            } else {
                "may not be specified for this operator"
            };
            let field = format!("{field}.values");
            causes.push(Cause::invalid(field, &expression["values"], detail));
        }
    }
}

pub(super) fn validate_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    for key in ["scopes", "scopeSelector"] {
        if at(new, &["spec", key]) != at(old, &["spec", key]) {
            let detail = "field is immutable";
            causes.push(Cause::invalid(
                format!("spec.{key}"),
                &new["spec"][key],
                detail,
            ));
        }
    }
}

/// Whether a quota counts a Pod or another object.
fn applies(quota: &Value, resource: &Resource, object: &Value) -> bool {
    let spec = at(quota, &["spec"]);
    let scopes = items(&spec["scopes"]).iter().filter_map(Value::as_str);
    let expressions = items(at(spec, &["scopeSelector", "matchExpressions"]));
    let is_claim = resource.kind == PERSISTENT_VOLUME_CLAIMS.kind;
    let mut scopes = scopes.map(|scope| (scope, &Value::Null)).chain(
        expressions
            .iter()
            .map(|expression| (text(expression, &["scopeName"]), expression)),
    );
    scopes.all(|(scope, expression)| {
        if scope == "VolumeAttributesClass" {
            let class = text(object, &["spec", "volumeAttributesClassName"]);
            is_claim && selects(expression, class)
        } else {
            resource.kind == PODS.kind && is_in_scope(scope, expression, object)
        }
    })
}

fn is_in_scope(scope: &str, expression: &Value, pod: &Value) -> bool {
    let spec = at(pod, &["spec"]);
    let has_deadline = spec["activeDeadlineSeconds"].as_i64().is_some();
    match scope {
        "Terminating" => has_deadline,
        "NotTerminating" => !has_deadline,
        "BestEffort" => qos_class(pod) == "BestEffort",
        "NotBestEffort" => qos_class(pod) != "BestEffort",
        "PriorityClass" => selects(expression, text(spec, &["priorityClassName"])),
        "CrossNamespacePodAffinity" => ["podAffinity", "podAntiAffinity"].iter().any(|kind| {
            let affinity = at(spec, &["affinity", kind]);
            let required = items(&affinity["requiredDuringSchedulingIgnoredDuringExecution"]);
            let preferred = items(&affinity["preferredDuringSchedulingIgnoredDuringExecution"]);
            let preferred = preferred.iter().map(|term| &term["podAffinityTerm"]);
            required.iter().chain(preferred).any(|term| {
                !items(&term["namespaces"]).is_empty() || !term["namespaceSelector"].is_null()
            })
        }),
        _ => false,
    }
}

/// Whether an expression of a quota is about a class. The name is empty for objects without one.
fn selects(expression: &Value, class: &str) -> bool {
    let is_listed = items(&expression["values"])
        .iter()
        .any(|value| value == class);
    match text(expression, &["operator"]) {
        "In" => is_listed,
        "NotIn" => !is_listed,
        "DoesNotExist" => class.is_empty(),
        _ => !class.is_empty(),
    }
}

/// What an object uses, by the names that quotas have for it.
fn usage(resource: &Resource, object: &Value, now: OffsetDateTime) -> Usage {
    let mut usage = Usage::new();
    let count = match resource.group {
        "" => format!("count/{}", resource.plural),
        group => format!("count/{}.{group}", resource.plural),
    };
    usage.insert(count, 1.0);
    if resource.kind == PODS.kind {
        if !is_gone(object, now) {
            usage.insert("pods".to_owned(), 1.0);
            for (name, amount) in totals(object, "requests") {
                usage.insert(format!("requests.{name}"), amount);
                if !name.contains('/') {
                    usage.insert(name, amount);
                }
            }
            for (name, amount) in totals(object, "limits") {
                usage.insert(format!("limits.{name}"), amount);
            }
        }
        return usage;
    }
    if resource.group.is_empty() && OBJECTS.contains(&resource.plural) {
        usage.insert(resource.plural.to_owned(), 1.0);
    }
    if resource.kind == PERSISTENT_VOLUME_CLAIMS.kind {
        let class = text(object, &["spec", "storageClassName"]);
        let size = requested(object);
        usage.insert("requests.storage".to_owned(), size);
        if !class.is_empty() {
            let resource = |name| format!("{class}{CLASS_SUFFIX}{name}");
            usage.insert(resource("requests.storage"), size);
            usage.insert(resource("persistentvolumeclaims"), 1.0);
        }
    }
    if resource.kind == SERVICES.kind {
        let spec = at(object, &["spec"]);
        let is_balanced = spec["type"] == "LoadBalancer";
        let ports = items(&spec["ports"]);
        let has_ports = spec["type"] == "NodePort"
            || is_balanced && spec["allocateLoadBalancerNodePorts"] != false;
        // Load balancers without such ports can still ask for some.
        let ports = ports
            .iter()
            .filter(|port| has_ports || port["nodePort"].as_u64().is_some_and(|port| port > 0))
            .count();
        usage.insert(
            "services.loadbalancers".to_owned(),
            f64::from(u8::from(is_balanced)),
        );
        let ports = u32::try_from(ports).unwrap_or(u32::MAX);
        usage.insert("services.nodeports".to_owned(), ports.into());
    }
    usage
}

/// Whether a Pod does not need its resources anymore.
fn is_gone(pod: &Value, now: OffsetDateTime) -> bool {
    let metadata = &pod["metadata"];
    let grace = metadata["deletionGracePeriodSeconds"].as_i64().unwrap_or(0);
    let end = parse_timestamp(text(metadata, &["deletionTimestamp"]));
    ["Succeeded", "Failed"].contains(&text(pod, &["status", "phase"]))
        || end.is_some_and(|end| end.saturating_add(Duration::seconds(grace)) < now)
}

impl Registry {
    /// What the objects in a namespace use of the resources in a quota.
    pub(crate) fn used(&self, quota: &Value, now: OffsetDateTime) -> Result<Usage, ApiError> {
        let hard = at(quota, &["spec", "hard"]).as_object();
        let mut total: Usage = hard
            .into_iter()
            .flatten()
            .map(|(name, _)| (name.clone(), 0.0))
            .collect();
        let counted: Vec<_> = RESOURCES
            .iter()
            .filter(|resource| resource.namespaced)
            .filter(|resource| total.keys().any(|name| concerns(name, resource)))
            .collect();
        for resource in counted {
            let scope = Scope {
                resource,
                namespace: Some(text(quota, &["metadata", "namespace"]).to_owned()),
            };
            for object in self.list(&scope, &Filter::default())?.0 {
                if !applies(quota, resource, &object) {
                    continue;
                }
                for (name, amount) in usage(resource, &object, now) {
                    if let Some(total) = total.get_mut(&name) {
                        *total += amount;
                    }
                }
            }
        }
        Ok(total)
    }

    /// Refuse an object that needs more than the quotas of its namespace leave. The caller holds a
    /// lock until the object is stored.
    pub(super) fn check_quotas(
        &self,
        scope: &Scope,
        new: &Value,
        old: Option<&Value>,
    ) -> Result<(), ApiError> {
        let resource = scope.resource;
        let now = OffsetDateTime::now_utc();
        let quotas = Scope {
            resource: &RESOURCE_QUOTAS,
            namespace: scope.namespace.clone(),
        };
        let mut needed = usage(resource, new, now);
        for (name, amount) in old.map(|old| usage(resource, old, now)).unwrap_or_default() {
            *needed.entry(name).or_default() -= amount;
        }
        for quota in self.list(&quotas, &Filter::default())?.0 {
            let hard = at(&quota, &["spec", "hard"]).as_object();
            let hard: Usage = hard
                .into_iter()
                .flatten()
                .filter_map(|(name, amount)| Some((name.clone(), quantity(amount)?)))
                .collect();
            if !applies(&quota, resource, new) {
                continue;
            }
            let quota_name = name(&quota);
            // A generated name is different in every attempt. Controllers would take each error for
            // a new one.
            let object = match text(new, &["metadata", "generateName"]) {
                "" => name(new),
                prefix => prefix,
            };
            let refuse = |message: &str| Err(ApiError::forbidden(resource, object, message));
            if resource.kind == PODS.kind && old.is_none() {
                let missing = unspecified(new, &hard);
                if !missing.is_empty() {
                    let message = format!("failed quota: {quota_name}: must specify {missing}");
                    return refuse(&message);
                }
            }
            let is_relevant = |name: &String| needed.get(name).is_some_and(|needed| *needed > 0.0);
            if !hard.keys().any(is_relevant) {
                continue;
            }
            let used = self.used(&quota, now)?;
            let exceeded: Vec<_> = hard
                .iter()
                .filter(|(name, hard)| {
                    is_relevant(name) && exceeds(used[*name] + needed[*name], **hard)
                })
                .map(|(name, _)| name)
                .collect();
            if !exceeded.is_empty() {
                let show = |amounts: &Usage| {
                    let texts = exceeded.iter().map(|name| {
                        let amount = quantity_text(name, amounts[*name]);
                        format!("{name}={amount}")
                    });
                    texts.collect::<Vec<_>>().join(",")
                };
                return refuse(&format!(
                    "exceeded quota: {quota_name}, requested: {}, used: {}, limited: {}",
                    show(&needed),
                    show(&used),
                    show(&hard),
                ));
            }
        }
        Ok(())
    }
}

/// Compare amounts without the errors of adding fractions.
fn exceeds(amount: f64, limit: f64) -> bool {
    amount - limit > 1e-6
}

/// Whether a name in a quota is about objects of this type.
fn concerns(quota: &str, resource: &Resource) -> bool {
    if let Some(counted) = quota.strip_prefix("count/") {
        let (plural, group) = counted.split_once('.').unwrap_or((counted, ""));
        return plural == resource.plural && group == resource.group;
    }
    if quota == "requests.storage" || quota.contains(CLASS_SUFFIX) {
        return resource.kind == PERSISTENT_VOLUME_CLAIMS.kind;
    }
    match quota.split_once('.').map_or(quota, |(start, _)| start) {
        start if OBJECTS.contains(&start) => resource.group.is_empty() && start == resource.plural,
        // Everything else is about what containers need.
        _ => resource.kind == PODS.kind,
    }
}

/// The containers that do not say how much they need of a limited resource.
fn unspecified(pod: &Value, hard: &Usage) -> String {
    let missing = hard.keys().filter_map(|name| {
        let short = name.strip_prefix("requests.").unwrap_or(name);
        if !COMPUTE.contains(&short) {
            return None;
        }
        let (kind, resource) = short.split_once('.').unwrap_or(("requests", short));
        let containers = ["initContainers", "containers"].into_iter();
        let containers: Vec<_> = containers
            .flat_map(|list| items(at(pod, &["spec", list])))
            .filter(|container| container["resources"][kind][resource].is_null())
            .map(|container| text(container, &["name"]))
            .collect();
        (!containers.is_empty()).then(|| format!("{name} for: {}", containers.join(",")))
    });
    missing.collect::<Vec<_>>().join("; ")
}

/// Write amounts as a part of the status of a quota.
pub(crate) fn describe(usage: &Usage) -> Value {
    let amounts = usage.iter();
    let amounts: Map<_, _> = amounts
        .map(|(name, amount)| (name.clone(), json!(quantity_text(name, *amount))))
        .collect();
    amounts.into()
}
