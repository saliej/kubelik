//! Defaults and rules for Pods.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::document::{at, items, set_default, text};
use super::error::Cause;
use super::validation::{one_of, quantity, unique_names};

const CONTAINER_LISTS: [&str; 2] = ["initContainers", "containers"];

pub(super) fn prepare(pod: &mut Value) {
    pod["status"] = json!({"phase": "Pending", "qosClass": qos_class(pod)});
}

pub(super) fn set_defaults(pod: &mut Value) {
    let Some(spec) = pod.get_mut("spec").filter(|spec| spec.is_object()) else {
        return;
    };
    set_default(spec, "restartPolicy", "Always");
    set_default(spec, "dnsPolicy", "ClusterFirst");
    set_default(spec, "schedulerName", "default-scheduler");
    set_default(spec, "terminationGracePeriodSeconds", 30);
    set_default(spec, "securityContext", json!({}));
    set_default(spec, "enableServiceLinks", true);
    set_default(spec, "priority", 0);
    set_default(spec, "preemptionPolicy", "PreemptLowerPriority");

    let host_network = at(spec, &["hostNetwork"]) == &Value::Bool(true);
    for list in CONTAINER_LISTS {
        for container in list_mut(spec, list) {
            set_container_defaults(container, host_network);
        }
    }
    for volume in list_mut(spec, "volumes") {
        set_volume_defaults(volume);
    }
}

fn list_mut<'a>(document: &'a mut Value, key: &str) -> impl Iterator<Item = &'a mut Value> {
    document
        .get_mut(key)
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
}

fn set_container_defaults(container: &mut Value, host_network: bool) {
    let policy = match tag(text(container, &["image"])) {
        Some("latest") | None => "Always",
        Some(_) => "IfNotPresent",
    };
    set_default(container, "imagePullPolicy", policy);
    set_default(container, "terminationMessagePath", "/dev/termination-log");
    set_default(container, "terminationMessagePolicy", "File");
    set_default(container, "resources", json!({}));

    // Limits without requests mean that the same amount is requested.
    let limits = at(container, &["resources", "limits"]).clone();
    if let Some(limits) = limits.as_object().filter(|limits| !limits.is_empty()) {
        let resources = &mut container["resources"];
        set_default(resources, "requests", json!({}));
        for (name, amount) in limits {
            set_default(&mut resources["requests"], name, amount.clone());
        }
    }

    for port in list_mut(container, "ports") {
        set_default(port, "protocol", "TCP");
        if host_network {
            let number = port["containerPort"].clone();
            set_default(port, "hostPort", number);
        }
    }
    for variable in list_mut(container, "env") {
        if let Some(reference) = variable.pointer_mut("/valueFrom/fieldRef") {
            set_default(reference, "apiVersion", "v1");
        }
    }
    for probe in ["livenessProbe", "readinessProbe", "startupProbe"] {
        let Some(probe) = container.get_mut(probe).filter(|probe| probe.is_object()) else {
            continue;
        };
        set_default(probe, "timeoutSeconds", 1);
        set_default(probe, "periodSeconds", 10);
        set_default(probe, "successThreshold", 1);
        set_default(probe, "failureThreshold", 3);
        if let Some(request) = probe.get_mut("httpGet") {
            set_default(request, "path", "/");
            set_default(request, "scheme", "HTTP");
        }
    }
}

/// The tag of an image reference. A digest identifies an image as precisely as a fixed tag.
fn tag(image: &str) -> Option<&str> {
    if let Some((_, digest)) = image.split_once('@') {
        return Some(digest);
    }
    let last = image.rsplit('/').next()?;
    last.split_once(':').map(|(_, tag)| tag)
}

fn set_volume_defaults(volume: &mut Value) {
    let has_source = volume.as_object().is_some_and(|volume| {
        volume
            .iter()
            .any(|(key, value)| key != "name" && !value.is_null())
    });
    if !has_source {
        set_default(volume, "emptyDir", json!({}));
    }
    // 420 is mode 0644.
    for source in ["configMap", "secret", "projected", "downwardAPI"] {
        if let Some(source) = volume.get_mut(source) {
            set_default(source, "defaultMode", 420);
        }
    }
    if let Some(path) = volume.get_mut("hostPath") {
        set_default(path, "type", "");
    }
}

pub(super) fn validate(pod: &Value, causes: &mut Vec<Cause>) {
    let spec = at(pod, &["spec"]);
    if items(&spec["containers"]).is_empty() {
        causes.push(Cause::required("spec.containers", ""));
    }
    one_of(
        spec,
        &["restartPolicy"],
        "spec.restartPolicy",
        &["Always", "OnFailure", "Never"],
        causes,
    );
    one_of(
        spec,
        &["dnsPolicy"],
        "spec.dnsPolicy",
        &["ClusterFirstWithHostNet", "ClusterFirst", "Default", "None"],
        causes,
    );
    not_negative(spec, "terminationGracePeriodSeconds", "spec", causes);

    let mut volumes = HashSet::new();
    unique_names(&spec["volumes"], "spec.volumes", &mut volumes, causes);
    for (index, volume) in items(&spec["volumes"]).iter().enumerate() {
        let sources = volume.as_object().map_or(0, |volume| {
            volume
                .iter()
                .filter(|(key, value)| *key != "name" && !value.is_null())
                .count()
        });
        if sources > 1 {
            causes.push(Cause::forbidden(
                format!("spec.volumes[{index}]"),
                "may not specify more than 1 volume type",
            ));
        }
    }

    // Names must differ across both lists.
    let mut names = HashSet::new();
    for list in CONTAINER_LISTS {
        let field = format!("spec.{list}");
        unique_names(&spec[list], &field, &mut names, causes);
        for (index, container) in items(&spec[list]).iter().enumerate() {
            validate_container(container, &format!("{field}[{index}]"), &volumes, causes);
        }
    }
}

fn not_negative(document: &Value, key: &str, field: &str, causes: &mut Vec<Cause>) {
    let value = &document[key];
    if value.as_i64().is_some_and(|number| number < 0) {
        let detail = "must be greater than or equal to 0";
        causes.push(Cause::invalid(format!("{field}.{key}"), value, detail));
    }
}

fn validate_container(
    container: &Value,
    field: &str,
    volumes: &HashSet<&str>,
    causes: &mut Vec<Cause>,
) {
    let image = text(container, &["image"]);
    if image.is_empty() {
        causes.push(Cause::required(format!("{field}.image"), ""));
    } else if image.trim() != image {
        causes.push(Cause::invalid(
            format!("{field}.image"),
            &container["image"],
            "must not have leading or trailing whitespace",
        ));
    }
    one_of(
        container,
        &["imagePullPolicy"],
        &format!("{field}.imagePullPolicy"),
        &["Always", "IfNotPresent", "Never"],
        causes,
    );
    one_of(
        container,
        &["terminationMessagePolicy"],
        &format!("{field}.terminationMessagePolicy"),
        &["File", "FallbackToLogsOnError"],
        causes,
    );

    for (index, port) in items(&container["ports"]).iter().enumerate() {
        let field = format!("{field}.ports[{index}]");
        for key in ["containerPort", "hostPort"] {
            let value = &port[key];
            let is_valid = match value.as_i64() {
                Some(number) => (1..=65535).contains(&number),
                None => key == "hostPort",
            };
            if !is_valid {
                let detail = "must be between 1 and 65535, inclusive";
                causes.push(Cause::invalid(format!("{field}.{key}"), value, detail));
            }
        }
        let protocols = ["SCTP", "TCP", "UDP"];
        one_of(
            port,
            &["protocol"],
            &format!("{field}.protocol"),
            &protocols,
            causes,
        );
    }

    for (index, variable) in items(&container["env"]).iter().enumerate() {
        let field = format!("{field}.env[{index}]");
        let name = text(variable, &["name"]);
        if name.is_empty() {
            causes.push(Cause::required(format!("{field}.name"), ""));
        } else if name.contains('=') || !name.bytes().all(|byte| (b' '..=b'~').contains(&byte)) {
            causes.push(Cause::invalid(
                format!("{field}.name"),
                &variable["name"],
                "must consist only of printable ASCII characters other than '='",
            ));
        }
        if !text(variable, &["value"]).is_empty() && !variable["valueFrom"].is_null() {
            causes.push(Cause::invalid(
                format!("{field}.valueFrom"),
                &json!(""),
                "may not be specified when `value` is not empty",
            ));
        }
    }

    let mut paths = HashSet::new();
    for (index, mount) in items(&container["volumeMounts"]).iter().enumerate() {
        let field = format!("{field}.volumeMounts[{index}]");
        let name = text(mount, &["name"]);
        if !volumes.contains(name) {
            causes.push(Cause {
                field: format!("{field}.name"),
                reason: "FieldValueNotFound",
                message: format!("Not found: {name:?}"),
            });
        }
        let path = text(mount, &["mountPath"]);
        if path.is_empty() {
            causes.push(Cause::required(format!("{field}.mountPath"), ""));
        } else if !paths.insert(path) {
            causes.push(Cause::invalid(
                format!("{field}.mountPath"),
                &mount["mountPath"],
                "must be unique",
            ));
        }
    }
    validate_resources(
        &container["resources"],
        &format!("{field}.resources"),
        causes,
    );
}

fn validate_resources(resources: &Value, field: &str, causes: &mut Vec<Cause>) {
    for kind in ["limits", "requests"] {
        for (name, amount) in resources[kind].as_object().into_iter().flatten() {
            let field = format!("{field}.{kind}[{name}]");
            match quantity(amount) {
                None => causes.push(Cause::invalid(field, amount, "must be a valid quantity")),
                Some(value) if value < 0.0 => {
                    let detail = "must be greater than or equal to 0";
                    causes.push(Cause::invalid(field, amount, detail));
                }
                Some(value) if kind == "requests" => {
                    let limit = &resources["limits"][name];
                    if quantity(limit).is_some_and(|limit| value > limit) {
                        let detail =
                            format!("must be less than or equal to {name} limit of {limit}");
                        causes.push(Cause::invalid(field, amount, &detail));
                    }
                }
                Some(_) => {}
            }
        }
    }
}

/// Most of a Pod cannot change after its creation.
pub(super) fn validate_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    // Undo the permitted changes. Whatever still differs is not permitted.
    let mut spec = at(new, &["spec"]).clone();
    let old = at(old, &["spec"]);
    if let Some(fields) = spec.as_object_mut() {
        let key = "activeDeadlineSeconds";
        match old.get(key) {
            Some(value) => fields.insert(key.to_owned(), value.clone()),
            None => fields.remove(key),
        };
    }
    let tolerations_kept = items(&old["tolerations"])
        .iter()
        .all(|toleration| items(&spec["tolerations"]).contains(toleration));
    if tolerations_kept && let Some(fields) = spec.as_object_mut() {
        match old.get("tolerations") {
            Some(value) => fields.insert("tolerations".to_owned(), value.clone()),
            None => fields.remove("tolerations"),
        };
    }
    for list in CONTAINER_LISTS {
        for (container, old) in list_mut(&mut spec, list).zip(items(&old[list])) {
            container["image"] = old["image"].clone();
        }
    }
    if spec != *old {
        causes.push(Cause::forbidden(
            "spec",
            "pod updates may not change fields other than `spec.containers[*].image`, \
             `spec.initContainers[*].image`, `spec.activeDeadlineSeconds` or `spec.tolerations` \
             (only additions to existing tolerations)",
        ));
    }
}

/// The quality of service class, which decides which Pods are evicted first.
fn qos_class(pod: &Value) -> &'static str {
    let spec = at(pod, &["spec"]);
    let mut any = false;
    let mut guaranteed = true;
    for container in CONTAINER_LISTS.iter().flat_map(|list| items(&spec[*list])) {
        for name in ["cpu", "memory"] {
            let amount = |kind: &str| {
                quantity(&container["resources"][kind][name]).filter(|amount| *amount > 0.0)
            };
            let (request, limit) = (amount("requests"), amount("limits"));
            any |= request.is_some() || limit.is_some();
            guaranteed &= limit.is_some() && request == limit;
        }
    }
    match (any, guaranteed) {
        (false, _) => "BestEffort",
        (true, true) => "Guaranteed",
        (true, false) => "Burstable",
    }
}
