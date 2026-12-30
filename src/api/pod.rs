//! Defaults and rules for Pods.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::configuration::check_key;
use super::document::{at, items, set_default, text};
use super::error::Cause;
use super::storage;
use super::validation::{
    at_least_one, check_sub_path, not_negative, one_of, quantity, unique_names,
};

const CONTAINER_LISTS: [&str; 2] = ["initContainers", "containers"];
/// Containers for debugging that are added while the Pod runs.
const EPHEMERAL: &str = "ephemeralContainers";
/// What ephemeral containers cannot have, because they get no guarantees.
const NOT_EPHEMERAL: [&str; 6] = [
    "lifecycle",
    "livenessProbe",
    "ports",
    "readinessProbe",
    "resources",
    "startupProbe",
];

/// Settings of a Pod that only Linux has, and that mean nothing if they are false.
const HOST_SETTINGS: [&str; 3] = ["hostPID", "hostIPC", "shareProcessNamespace"];
const LINUX_POD_SETTINGS: [&str; 11] = [
    "appArmorProfile",
    "fsGroup",
    "fsGroupChangePolicy",
    "runAsGroup",
    "runAsUser",
    "seLinuxChangePolicy",
    "seLinuxOptions",
    "seccompProfile",
    "supplementalGroups",
    "supplementalGroupsPolicy",
    "sysctls",
];
const LINUX_SETTINGS: [&str; 10] = [
    "allowPrivilegeEscalation",
    "appArmorProfile",
    "capabilities",
    "privileged",
    "procMount",
    "readOnlyRootFilesystem",
    "runAsGroup",
    "runAsUser",
    "seLinuxOptions",
    "seccompProfile",
];

/// All containers of a Pod.
pub(crate) fn containers(pod: &Value) -> impl Iterator<Item = &Value> {
    let lists = CONTAINER_LISTS.into_iter().chain([EPHEMERAL]);
    lists.flat_map(|list| items(at(pod, &["spec", list])))
}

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

    let host_network = at(spec, &["hostNetwork"]) == &Value::Bool(true);
    for list in CONTAINER_LISTS {
        for container in list_mut(spec, list) {
            set_container_defaults(container, host_network);
        }
    }
    for container in list_mut(spec, EPHEMERAL) {
        set_container_defaults(container, false);
        if let Some(fields) = container.as_object_mut()
            && fields["resources"] == json!({})
        {
            fields.remove("resources");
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

/// All containers, and whether they are init containers.
pub(super) fn containers_mut(pod: &mut Value) -> impl Iterator<Item = (bool, &mut Value)> {
    let spec = pod.get_mut("spec").and_then(Value::as_object_mut);
    let lists = spec.into_iter().flatten();
    lists
        .filter(|(key, _)| CONTAINER_LISTS.contains(&key.as_str()))
        .flat_map(|(key, list)| {
            let is_init = key == "initContainers";
            let containers = list.as_array_mut().into_iter().flatten();
            containers.map(move |container| (is_init, container))
        })
}

fn set_container_defaults(container: &mut Value, host_network: bool) {
    set_default(
        container,
        "imagePullPolicy",
        pull_policy(text(container, &["image"])),
    );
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
        set_handler_defaults(probe);
    }
    for hook in ["postStart", "preStop"] {
        if let Some(hook) = container.pointer_mut(&format!("/lifecycle/{hook}")) {
            set_handler_defaults(hook);
        }
    }
}

fn set_handler_defaults(handler: &mut Value) {
    if let Some(request) = handler.get_mut("httpGet") {
        set_default(request, "path", "/");
        set_default(request, "scheme", "HTTP");
    }
    if let Some(call) = handler.get_mut("grpc") {
        set_default(call, "service", "");
    }
}

/// The default pull policy of an image reference, as upstream: only the tag "latest", which is
/// also the tag of a reference without tag or digest, means pulling every time.
fn pull_policy(image: &str) -> &'static str {
    if image.is_empty() {
        return "IfNotPresent";
    }
    let (name, digest) = match image.split_once('@') {
        Some((name, digest)) => (name, Some(digest)),
        None => (image, None),
    };
    let last = name.rsplit('/').next().unwrap_or_default();
    match (last.split_once(':'), digest) {
        (Some((_, "latest")), _) | (None, None) => "Always",
        _ => "IfNotPresent",
    }
}

fn set_volume_defaults(volume: &mut Value) {
    if let Some(image) = volume.get_mut("image").filter(|image| image.is_object()) {
        set_default(
            image,
            "pullPolicy",
            pull_policy(text(image, &["reference"])),
        );
    }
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
    if let Some(projected) = volume.get_mut("projected") {
        for source in list_mut(projected, "sources") {
            if let Some(token) = source.get_mut("serviceAccountToken") {
                set_default(token, "expirationSeconds", 3600);
            }
        }
    }
    if let Some(path) = volume.get_mut("hostPath") {
        set_default(path, "type", "");
    }
    storage::set_pod_volume_defaults(volume);
}

pub(super) fn validate(pod: &Value, causes: &mut Vec<Cause>) {
    validate_spec(at(pod, &["spec"]), "spec", causes);
}

/// Check the specification of a Pod, which is found at `field` in the object.
pub(super) fn validate_spec(spec: &Value, field: &str, causes: &mut Vec<Cause>) {
    if items(&spec["containers"]).is_empty() {
        causes.push(Cause::required(format!("{field}.containers"), ""));
    }
    one_of(
        spec,
        &["restartPolicy"],
        &format!("{field}.restartPolicy"),
        &["Always", "OnFailure", "Never"],
        causes,
    );
    one_of(
        spec,
        &["dnsPolicy"],
        &format!("{field}.dnsPolicy"),
        &["ClusterFirstWithHostNet", "ClusterFirst", "Default", "None"],
        causes,
    );
    validate_system(spec, field, causes);
    not_negative(spec, "terminationGracePeriodSeconds", field, causes);
    at_least_one(spec, "activeDeadlineSeconds", field, causes);
    validate_sysctls(spec, &format!("{field}.securityContext.sysctls"), causes);
    let security = format!("{field}.securityContext");
    validate_profiles(&spec["securityContext"], &security, causes);
    let own_users = spec["hostUsers"] == false;
    for list in CONTAINER_LISTS.into_iter().chain([EPHEMERAL]) {
        for (index, container) in items(&spec[list]).iter().enumerate() {
            let field = format!("{field}.{list}[{index}].securityContext");
            let security = &container["securityContext"];
            validate_profiles(security, &field, causes);
            if security["procMount"] == "Unmasked" && !own_users {
                let field = format!("{field}.procMount");
                let detail = "`hostUsers` must be false to use `Unmasked`";
                causes.push(Cause::invalid(field, &security["procMount"], detail));
            }
        }
    }

    let mut volumes = HashSet::new();
    unique_names(
        &spec["volumes"],
        &format!("{field}.volumes"),
        &mut volumes,
        causes,
    );
    for (index, volume) in items(&spec["volumes"]).iter().enumerate() {
        let sources = volume.as_object().map_or(0, |volume| {
            volume
                .iter()
                .filter(|(key, value)| *key != "name" && !value.is_null())
                .count()
        });
        if sources > 1 {
            causes.push(Cause::forbidden(
                format!("{field}.volumes[{index}]"),
                "may not specify more than 1 volume type",
            ));
        }
        validate_volume(volume, &format!("{field}.volumes[{index}]"), causes);
    }

    // Names must differ across both lists.
    let mut names = HashSet::new();
    for list in CONTAINER_LISTS {
        let field = format!("{field}.{list}");
        unique_names(&spec[list], &field, &mut names, causes);
        for (index, container) in items(&spec[list]).iter().enumerate() {
            let field = format!("{field}[{index}]");
            validate_container(container, &field, &volumes, causes);
            validate_resize_policy(spec, container, &field, causes);
            let ends = list == "initContainers" && container["restartPolicy"] != "Always";
            validate_health(container, &field, ends, causes);
        }
    }
    validate_ephemeral(spec, field, &mut names, &volumes, causes);
    validate_claims(spec, field, causes);
}

/// Devices that the Pod claims, and the containers that use them, as upstream checks them.
fn validate_claims(spec: &Value, field: &str, causes: &mut Vec<Cause>) {
    let mut claims = HashSet::new();
    let list = format!("{field}.resourceClaims");
    unique_names(&spec["resourceClaims"], &list, &mut claims, causes);
    for (index, claim) in items(&spec["resourceClaims"]).iter().enumerate() {
        let sources = ["resourceClaimName", "resourceClaimTemplateName"]
            .iter()
            .filter(|source| !text(claim, &[source]).is_empty())
            .count();
        if sources != 1 {
            let detail = "must specify one of: `resourceClaimName`, `resourceClaimTemplateName`";
            causes.push(Cause::invalid(format!("{list}[{index}]"), claim, detail));
        }
        for source in ["resourceClaimName", "resourceClaimTemplateName"] {
            let name = text(claim, &[source]);
            if !name.is_empty() && !super::validation::is_dns_subdomain(name) {
                let field = format!("{list}[{index}].{source}");
                causes.push(Cause::invalid(
                    field,
                    &claim[source],
                    "must be a DNS subdomain",
                ));
            }
        }
    }
    if !items(at(spec, &["resources", "claims"])).is_empty() {
        let detail = "claims cannot be set for Pod resources";
        causes.push(Cause::forbidden(
            format!("{field}.resources.claims"),
            detail,
        ));
    }
    for kind in CONTAINER_LISTS {
        for (index, container) in items(&spec[kind]).iter().enumerate() {
            let path = format!("{field}.{kind}[{index}].resources.claims");
            let mut used_names = HashSet::new();
            for (number, used) in items(at(container, &["resources", "claims"]))
                .iter()
                .enumerate()
            {
                let name = text(used, &["name"]);
                if !used_names.insert((name, text(used, &["request"]))) {
                    causes.push(Cause::duplicate(format!("{path}[{number}]"), name));
                }
                if !claims.contains(name) {
                    let detail = "must be the name of an entry in `pod.spec.resourceClaims`";
                    causes.push(Cause::invalid(
                        format!("{path}[{number}].name"),
                        &used["name"],
                        detail,
                    ));
                }
            }
        }
    }
}

/// Settings of a Pod for another operating system do nothing there. Pod Security relies on this check,
/// because it does not look at them.
fn validate_system(spec: &Value, field: &str, causes: &mut Vec<Cause>) {
    let system = &spec["os"];
    if system.is_null() {
        return;
    }
    let is_windows = match text(system, &["name"]) {
        "linux" => false,
        "windows" => true,
        "" => {
            causes.push(Cause::required(format!("{field}.os.name"), ""));
            return;
        }
        other => {
            let supported = ["linux", "windows"];
            let field = format!("{field}.os.name");
            causes.push(Cause::unsupported(field, other, &supported));
            return;
        }
    };
    let mut refuse = |settings: &Value, keys: &[&str], field: &str| {
        for key in keys {
            let is_set = match &settings[*key] {
                Value::Null => false,
                Value::Array(list) => !list.is_empty(),
                Value::Bool(false) => !HOST_SETTINGS.contains(key),
                _ => true,
            };
            if is_set {
                let name = if is_windows { "windows" } else { "linux" };
                let detail = format!("cannot be set for a {name} pod");
                causes.push(Cause::forbidden(format!("{field}.{key}"), &detail));
            }
        }
    };
    let (for_pods, for_containers) = if is_windows {
        refuse(spec, &HOST_SETTINGS, field);
        refuse(spec, &["hostUsers"], field);
        (&LINUX_POD_SETTINGS[..], &LINUX_SETTINGS[..])
    } else {
        (&["windowsOptions"][..], &["windowsOptions"][..])
    };
    let security = &spec["securityContext"];
    refuse(security, for_pods, &format!("{field}.securityContext"));
    for list in CONTAINER_LISTS.into_iter().chain([EPHEMERAL]) {
        for (index, container) in items(&spec[list]).iter().enumerate() {
            let field = format!("{field}.{list}[{index}].securityContext");
            refuse(&container["securityContext"], for_containers, &field);
        }
    }
}

fn validate_ephemeral<'a>(
    spec: &'a Value,
    field: &str,
    names: &mut HashSet<&'a str>,
    volumes: &HashSet<&str>,
    causes: &mut Vec<Cause>,
) {
    let field = format!("{field}.{EPHEMERAL}");
    unique_names(&spec[EPHEMERAL], &field, names, causes);
    for (index, container) in items(&spec[EPHEMERAL]).iter().enumerate() {
        let field = format!("{field}[{index}]");
        validate_container(container, &field, volumes, causes);
        for key in NOT_EPHEMERAL {
            if !container[key].is_null() {
                let field = format!("{field}.{key}");
                causes.push(Cause::forbidden(
                    field,
                    "not allowed in ephemeral containers",
                ));
            }
        }
        let target = &container["targetContainerName"];
        let mut others = CONTAINER_LISTS.iter().flat_map(|list| items(&spec[*list]));
        let is_known = others.any(|other| other["name"] == *target);
        if target.as_str().is_some_and(|target| !target.is_empty()) && !is_known {
            let field = format!("{field}.targetContainerName");
            let detail = "must be the name of a container or an init container";
            causes.push(Cause::invalid(field, target, detail));
        }
    }
}

/// Check that a new Pod or a template has no ephemeral containers.
pub(super) fn validate_new(spec: &Value, field: &str, causes: &mut Vec<Cause>) {
    // As upstream, objects that already have such a policy keep it.
    for (index, container) in items(&spec["initContainers"]).iter().enumerate() {
        if container["restartPolicy"] == "Always" {
            continue;
        }
        for (position, policy) in items(&container["resizePolicy"]).iter().enumerate() {
            if policy["restartPolicy"] == "RestartContainer" {
                causes.push(Cause::invalid(
                    format!(
                        "{field}.initContainers[{index}].resizePolicy[{position}].restartPolicy"
                    ),
                    &policy["restartPolicy"],
                    "must not be set to 'RestartContainer' for non-sidecar initContainers",
                ));
            }
        }
    }
    if !items(&spec[EPHEMERAL]).is_empty() {
        let field = format!("{field}.{EPHEMERAL}");
        causes.push(Cause::forbidden(field, "cannot be set on create"));
    }
}

/// The checks of a new Pod that do not apply to templates: those can leave the image of a volume
/// to whoever makes the Pods. The volumes of a Pod do not change.
pub(super) fn validate_new_pod(spec: &Value, causes: &mut Vec<Cause>) {
    for (index, volume) in items(&spec["volumes"]).iter().enumerate() {
        let image = &volume["image"];
        if image.is_object() && text(image, &["reference"]).is_empty() {
            let field = format!("spec.volumes[{index}].image.reference");
            causes.push(Cause::required(field, ""));
        }
    }
}

/// Take over only what a resize can change: the resources and resize policies of containers. If
/// containers were added, removed or renamed, the changed list stays, so that the validation
/// refuses it.
pub(super) fn with_resize(old: &Value, changed: &Value) -> Value {
    let mut new = old.clone();
    for list in CONTAINER_LISTS {
        let wanted = items(at(changed, &["spec", list]));
        let present = items(at(old, &["spec", list]));
        let is_same = wanted.len() == present.len()
            && wanted
                .iter()
                .zip(present)
                .all(|(a, b)| a["name"] == b["name"]);
        if !is_same {
            new["spec"][list] = at(changed, &["spec", list]).clone();
            continue;
        }
        for (container, wanted) in list_mut(&mut new["spec"], list).zip(wanted) {
            for key in ["resources", "resizePolicy"] {
                match wanted.get(key) {
                    Some(value) => container[key] = value.clone(),
                    None => {
                        if let Some(fields) = container.as_object_mut() {
                            fields.remove(key);
                        }
                    }
                }
            }
        }
    }
    // Resizing Pod-level resources is not supported, and the validation says so.
    match at(changed, &["spec", "resources"]) {
        Value::Null => {
            if let Some(fields) = new["spec"].as_object_mut() {
                fields.remove("resources");
            }
        }
        value => new["spec"]["resources"] = value.clone(),
    }
    new
}

/// The resources that a resize can change.
const RESIZABLE: [&str; 2] = ["cpu", "memory"];

/// Check a resize of the containers of a Pod, as upstream does.
pub(super) fn validate_resize(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let annotations = at(old, &["metadata", "annotations"]);
    if !annotations["kubernetes.io/config.mirror"].is_null() {
        causes.push(Cause::forbidden("", "static pods cannot be resized"));
        return;
    }
    if text(old, &["spec", "os", "name"]) == "windows" {
        causes.push(Cause::forbidden("", "windows pods cannot be resized"));
        return;
    }
    let old_class = match text(old, &["status", "qosClass"]) {
        "" => qos_class(old),
        class => class,
    };
    if qos_class(new) != old_class {
        causes.push(Cause::invalid(
            "spec",
            &json!(old_class),
            "Pod QOS Class may not change as a result of resizing",
        ));
    }
    let has_pod_resources = |pod: &Value| {
        let resources = at(pod, &["spec", "resources"]);
        ["requests", "limits"].iter().any(|kind| {
            resources[kind]
                .as_object()
                .is_some_and(|list| !list.is_empty())
        })
    };
    if has_pod_resources(old) || has_pod_resources(new) {
        let detail = "resize of pods with pod-level resources is not supported";
        causes.push(Cause::forbidden("", detail));
        return;
    }
    let mut is_ordered = true;
    for (list, kind) in [
        ("containers", "containers"),
        ("initContainers", "initContainers"),
    ] {
        let wanted = items(at(new, &["spec", list]));
        let present = items(at(old, &["spec", list]));
        if wanted.len() != present.len() {
            let detail = format!("{kind} may not be added or removed on resize");
            causes.push(Cause::forbidden(format!("spec.{list}"), &detail));
            is_ordered = false;
            continue;
        }
        for (index, (a, b)) in wanted.iter().zip(present).enumerate() {
            if a["name"] != b["name"] {
                let detail = format!("{kind} may not be renamed or reordered on resize");
                causes.push(Cause::forbidden(
                    format!("spec.{list}[{index}].name"),
                    &detail,
                ));
                is_ordered = false;
            }
        }
    }
    if !is_ordered {
        return;
    }
    let mut spec = at(new, &["spec"]).clone();
    let old_spec = at(old, &["spec"]);
    let mut is_other_change = false;
    for list in CONTAINER_LISTS {
        let present = items(&old_spec[list]);
        for (index, (container, old)) in list_mut(&mut spec, list).zip(present).enumerate() {
            let field = format!("spec.{list}[{index}]");
            let is_sidecar = old["restartPolicy"] == "Always";
            if list == "initContainers" && !is_sidecar {
                if container != old {
                    let detail = "resources for non-sidecar init containers are immutable";
                    causes.push(Cause::forbidden("spec", detail));
                }
                continue;
            }
            for kind in ["requests", "limits"] {
                let wanted = container["resources"][kind].as_object();
                let present = old["resources"][kind].as_object();
                let is_removed = present
                    .into_iter()
                    .flatten()
                    .any(|(name, _)| !wanted.is_some_and(|wanted| wanted.contains_key(name)));
                if is_removed {
                    let detail = format!("resource {kind} cannot be removed");
                    causes.push(Cause::forbidden(
                        format!("{field}.resources.{kind}"),
                        &detail,
                    ));
                }
            }
            // Whatever still differs after taking over the old amounts cannot change.
            take_old_amounts(container, old);
            if container != old {
                is_other_change = true;
            }
        }
    }
    if is_other_change || (causes.is_empty() && spec != *old_spec) {
        causes.push(Cause::forbidden(
            "spec",
            "only cpu and memory resources are mutable",
        ));
    }
}

/// Replace the amounts of CPU and memory of a container by the old ones. Lists that only had
/// these disappear if the old container did not have them.
fn take_old_amounts(container: &mut Value, old: &Value) {
    let Some(fields) = container.as_object_mut() else {
        return;
    };
    let mut resources = fields.remove("resources").unwrap_or_else(|| json!({}));
    for kind in ["requests", "limits"] {
        let mut list = match resources.get(kind).and_then(Value::as_object) {
            Some(list) => list.clone(),
            None => serde_json::Map::new(),
        };
        for name in RESIZABLE {
            match old["resources"][kind].get(name) {
                Some(amount) => list.insert(name.to_owned(), amount.clone()),
                None => list.remove(name),
            };
        }
        let has_list = old["resources"].get(kind).is_some() || !list.is_empty();
        if let Some(object) = resources.as_object_mut() {
            if has_list {
                object.insert(kind.to_owned(), Value::Object(list));
            } else {
                object.remove(kind);
            }
        }
    }
    let is_empty = resources.as_object().is_some_and(serde_json::Map::is_empty);
    if !is_empty || old.get("resources").is_some() {
        fields.insert("resources".to_owned(), resources);
    }
}

/// Check how containers react to a resize.
fn validate_resize_policy(spec: &Value, container: &Value, field: &str, causes: &mut Vec<Cause>) {
    let policies = items(&container["resizePolicy"]);
    let field = format!("{field}.resizePolicy");
    let mut seen = HashSet::new();
    for (index, policy) in policies.iter().enumerate() {
        let name = text(policy, &["resourceName"]);
        if !seen.insert(name) {
            causes.push(Cause::duplicate(format!("{field}[{index}]"), name));
        }
        match name {
            "cpu" | "memory" => {}
            "" => causes.push(Cause::required(field.clone(), "")),
            _ => causes.push(Cause::unsupported(field.clone(), name, &["cpu", "memory"])),
        }
        let restart = text(policy, &["restartPolicy"]);
        match restart {
            "NotRequired" | "RestartContainer" => {}
            "" => causes.push(Cause::required(field.clone(), "")),
            _ => causes.push(Cause::unsupported(
                field.clone(),
                restart,
                &["NotRequired", "RestartContainer"],
            )),
        }
        if text(spec, &["restartPolicy"]) == "Never" && restart != "NotRequired" {
            causes.push(Cause::invalid(
                field.clone(),
                &policy["restartPolicy"],
                "must be 'NotRequired' when pod `restartPolicy` is 'Never'",
            ));
        }
    }
}

/// Take over only the ephemeral containers from a changed Pod.
pub(super) fn with_ephemeral(old: &Value, changed: &Value) -> Value {
    let mut new = old.clone();
    new["spec"][EPHEMERAL] = at(changed, &["spec", EPHEMERAL]).clone();
    if new["spec"][EPHEMERAL].is_null() {
        new["spec"][EPHEMERAL] = json!([]);
    }
    set_defaults(&mut new);
    if items(&new["spec"][EPHEMERAL]).is_empty()
        && let Some(spec) = new["spec"].as_object_mut()
    {
        spec.remove(EPHEMERAL);
    }
    new
}

/// Check that a change only adds ephemeral containers.
pub(super) fn validate_ephemeral_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let new = items(at(new, &["spec", EPHEMERAL]));
    for container in items(at(old, &["spec", EPHEMERAL])) {
        if !new.contains(container) {
            let name = text(container, &["name"]);
            let detail =
                format!("existing ephemeral container {name:?} may not be changed or removed");
            causes.push(Cause::forbidden(format!("spec.{EPHEMERAL}"), &detail));
        }
    }
}

/// Check the profiles for system calls and AppArmor. A path must not lead to other files.
fn validate_profiles(security: &Value, field: &str, causes: &mut Vec<Cause>) {
    for (key, name) in [
        ("seccompProfile", "seccomp"),
        ("appArmorProfile", "AppArmor"),
    ] {
        let profile = &security[key];
        if !profile.is_object() {
            continue;
        }
        let field = format!("{field}.{key}");
        let kinds = ["Localhost", "RuntimeDefault", "Unconfined"];
        match text(profile, &["type"]) {
            "" => causes.push(Cause::required(format!("{field}.type"), "")),
            kind if !kinds.contains(&kind) => {
                causes.push(Cause::unsupported(format!("{field}.type"), kind, &kinds));
            }
            _ => {}
        }
        let is_local = profile["type"] == "Localhost";
        let path = &profile["localhostProfile"];
        let field = format!("{field}.localhostProfile");
        let problem = match path.as_str() {
            None if is_local => {
                let detail = format!("must be set when {name} type is Localhost");
                causes.push(Cause::required(field, &detail));
                continue;
            }
            None => continue,
            Some(_) if !is_local => &format!("can only be set when {name} type is Localhost"),
            Some(path) if path.trim().is_empty() => "must not be empty",
            Some(path) if path.trim() != path => "must not be padded with whitespace",
            Some(path) if key == "seccompProfile" => match check_sub_path(path) {
                Ok(()) => continue,
                Err(problem) => problem,
            },
            Some(_) => continue,
        };
        causes.push(Cause::invalid(field, path, problem));
    }
}

/// Check kernel parameters. Which ones a node allows is up to its agent.
fn validate_sysctls(spec: &Value, field: &str, causes: &mut Vec<Cause>) {
    const RULE: &str = "must have parts of lower case letters, digits, '-', and '_' that are \
        separated by '.' or '/'";
    let is_edge = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let is_part = |part: &str| {
        let bytes = part.as_bytes();
        let mut all = bytes.iter();
        bytes.first().is_some_and(is_edge)
            && bytes.last().is_some_and(is_edge)
            && all.all(|byte| is_edge(byte) || b"-_".contains(byte))
    };
    let mut names = HashSet::new();
    let sysctls = items(at(spec, &["securityContext", "sysctls"]));
    for (index, sysctl) in sysctls.iter().enumerate() {
        let field = format!("{field}[{index}].name");
        let name = text(sysctl, &["name"]);
        let normal = name.replace('/', ".");
        let uses_host = |key: &str| spec[key] == true;
        if name.is_empty() {
            causes.push(Cause::required(field, ""));
        } else if name.len() > 253 || !normal.split('.').all(is_part) {
            causes.push(Cause::invalid(field, &sysctl["name"], RULE));
        } else if normal.starts_with("net.") && uses_host("hostNetwork") {
            let detail = "may not be specified when 'hostNetwork' is true";
            causes.push(Cause::invalid(field, &sysctl["name"], detail));
        } else if (normal.starts_with("kernel.shm")
            || normal.starts_with("kernel.msg")
            || normal.starts_with("fs.mqueue.")
            || normal == "kernel.sem")
            && uses_host("hostIPC")
        {
            let detail = "may not be specified when 'hostIPC' is true";
            causes.push(Cause::invalid(field, &sysctl["name"], detail));
        } else if !names.insert(normal) {
            causes.push(Cause::duplicate(field, name));
        }
    }
}

/// Check volumes whose files come from API objects, and those with a claim.
fn validate_volume(volume: &Value, field: &str, causes: &mut Vec<Cause>) {
    for (kind, name) in [
        ("configMap", "name"),
        ("secret", "secretName"),
        ("downwardAPI", ""),
    ] {
        validate_file_source(&volume[kind], &format!("{field}.{kind}"), name, causes);
    }
    storage::validate_pod_volume(volume, field, causes);
    if volume["hostPath"].is_object() {
        storage::validate_path(&volume["hostPath"], &format!("{field}.hostPath"), causes);
    }
    let image = &volume["image"];
    if image.is_object() {
        let at = format!("{field}.image");
        one_of(
            image,
            &["pullPolicy"],
            &format!("{at}.pullPolicy"),
            &["Always", "IfNotPresent", "Never"],
            causes,
        );
    }
    let projected = &volume["projected"];
    let field = format!("{field}.projected");
    validate_mode(projected, "defaultMode", &field, causes);
    for (index, source) in items(&projected["sources"]).iter().enumerate() {
        for (kind, name) in [
            ("configMap", "name"),
            ("secret", "name"),
            ("downwardAPI", ""),
        ] {
            let field = format!("{field}.sources[{index}].{kind}");
            validate_file_source(&source[kind], &field, name, causes);
        }
        let certificate = &source["podCertificate"];
        if !certificate.is_null() {
            let field = format!("{field}.sources[{index}].podCertificate");
            validate_certificate_source(certificate, &field, causes);
        }
        let bundle = &source["clusterTrustBundle"];
        if !bundle.is_null() {
            let field = format!("{field}.sources[{index}].clusterTrustBundle");
            validate_bundle_source(bundle, &field, causes);
        }
        let token = &source["serviceAccountToken"];
        if token.is_null() {
            continue;
        }
        let field = format!("{field}.sources[{index}].serviceAccountToken");
        validate_path(token, &field, causes);
        validate_lifetime(token, &field, causes);
    }
}

/// The kubelet makes a key and asks the signer for a certificate, which it writes to the paths.
fn validate_certificate_source(source: &Value, field: &str, causes: &mut Vec<Cause>) {
    use super::pod_certificates::{KEY_TYPES, validate_lifetime, validate_user_annotations};
    let signer = text(source, &["signerName"]);
    if signer.is_empty() {
        causes.push(Cause::required(
            format!("{field}.signerName"),
            "Required value",
        ));
    } else if !super::certificates::is_signer_name(signer) {
        let detail =
            "must be a fully qualified domain and path of the form 'example.com/signer-name'";
        let path = format!("{field}.signerName");
        causes.push(Cause::invalid(path, &source["signerName"], detail));
    }
    let key = text(source, &["keyType"]);
    if !KEY_TYPES.contains(&key) {
        causes.push(Cause::unsupported(
            format!("{field}.keyType"),
            key,
            &KEY_TYPES,
        ));
    }
    let lifetime = format!("{field}.maxExpirationSeconds");
    validate_lifetime(&source["maxExpirationSeconds"], signer, &lifetime, causes);
    let annotations = format!("{field}.userAnnotations");
    validate_user_annotations(&source["userAnnotations"], &annotations, causes);
    let bundle = text(source, &["credentialBundlePath"]);
    let (key_path, chain_path) = (
        text(source, &["keyPath"]),
        text(source, &["certificateChainPath"]),
    );
    if bundle.is_empty() && key_path.is_empty() && chain_path.is_empty() {
        let detail = "must specify at least one of credentialBundlePath, keyPath, and \
                      certificateChainPath";
        causes.push(Cause::required(field.to_owned(), detail));
    }
    if key_path.is_empty() != chain_path.is_empty() {
        let detail = "keyPath and certificateChainPath must be set together";
        causes.push(Cause::invalid(field.to_owned(), source, detail));
    }
    let mut paths = HashSet::new();
    for kind in ["credentialBundlePath", "keyPath", "certificateChainPath"] {
        let path = text(source, &[kind]);
        if path.is_empty() {
            continue;
        }
        let at = format!("{field}.{kind}");
        if !is_inner_path(path) {
            let detail = "must be a relative path without '..'";
            causes.push(Cause::invalid(at, &source[kind], detail));
        } else if !paths.insert(path) {
            causes.push(Cause::duplicate(at, path));
        }
    }
}

/// Trust anchors come from one bundle by name, or from the bundles of a signer that a selector
/// picks, as upstream checks it.
fn validate_bundle_source(source: &Value, field: &str, causes: &mut Vec<Cause>) {
    let name = text(source, &["name"]);
    let signer = text(source, &["signerName"]);
    match (name.is_empty(), signer.is_empty()) {
        (false, false) | (true, true) => {
            let detail = "exactly one of [name, signerName] must be set";
            causes.push(Cause::invalid(field.to_owned(), source, detail));
        }
        (false, true) => {
            if !source["labelSelector"].is_null() {
                let detail = "labelSelector can only be set together with signerName";
                causes.push(Cause::forbidden(format!("{field}.labelSelector"), detail));
            }
            if name == "." || name == ".." || name.contains(['/', '%']) {
                let detail = "may not be '.' or '..', and may not contain '/' or '%'";
                causes.push(Cause::invalid(
                    format!("{field}.name"),
                    &source["name"],
                    detail,
                ));
            }
        }
        (true, false) => {
            if !super::certificates::is_signer_name(signer) {
                let detail = "must be a fully qualified domain and path of the form \
                              'example.com/signer-name'";
                let path = format!("{field}.signerName");
                causes.push(Cause::invalid(path, &source["signerName"], detail));
            }
            let selector = &source["labelSelector"];
            if !selector.is_null() && !selector.is_object() {
                let detail = "must be a label selector";
                causes.push(Cause::invalid(
                    format!("{field}.labelSelector"),
                    selector,
                    detail,
                ));
            }
        }
    }
    validate_path(source, field, causes);
}

/// Check how long a token should be valid.
pub(crate) fn validate_lifetime(token: &Value, field: &str, causes: &mut Vec<Cause>) {
    let seconds = &token["expirationSeconds"];
    let detail = match seconds.as_i64() {
        Some(..600) => "may not specify a duration less than 10 minutes",
        Some(value) if value > 1 << 32 => "may not specify a duration larger than 2^32 seconds",
        _ => return,
    };
    causes.push(Cause::invalid(
        format!("{field}.expirationSeconds"),
        seconds,
        detail,
    ));
}

/// Check where a file appears in a volume.
fn validate_path(item: &Value, field: &str, causes: &mut Vec<Cause>) {
    let field = format!("{field}.path");
    let path = text(item, &["path"]);
    if path.is_empty() {
        causes.push(Cause::required(field, ""));
    } else if !is_inner_path(path) {
        let detail = "must be a relative path without '..'";
        causes.push(Cause::invalid(field, &item["path"], detail));
    }
}

/// Check a list of files. `name` is the field that names the object, empty if there is none.
fn validate_file_source(source: &Value, field: &str, name: &str, causes: &mut Vec<Cause>) {
    if source.is_null() {
        return;
    }
    if !name.is_empty() && text(source, &[name]).is_empty() {
        causes.push(Cause::required(format!("{field}.{name}"), ""));
    }
    validate_mode(source, "defaultMode", field, causes);
    for (index, item) in items(&source["items"]).iter().enumerate() {
        let field = format!("{field}.items[{index}]");
        if !name.is_empty() {
            check_key(&item["key"], format!("{field}.key"), causes);
        }
        validate_path(item, &field, causes);
        validate_mode(item, "mode", &field, causes);
    }
}

fn validate_mode(source: &Value, key: &str, field: &str, causes: &mut Vec<Cause>) {
    let mode = &source[key];
    if mode
        .as_i64()
        .is_some_and(|mode| !(0..=0o777).contains(&mode))
    {
        let detail = "must be a number between 0 and 0777 (octal), both inclusive";
        causes.push(Cause::invalid(format!("{field}.{key}"), mode, detail));
    }
}

/// Whether a path stays below its directory. Names with two leading dots are used internally.
fn is_inner_path(path: &str) -> bool {
    !path.starts_with('/') && !path.starts_with("..") && path.split('/').all(|part| part != "..")
}

/// Check that a variable or a group of variables has one source, and the reference to an object.
fn validate_source(source: &Value, field: &str, causes: &mut Vec<Cause>) {
    let kinds = || {
        let fields = source.as_object().into_iter().flatten();
        fields.filter(|(key, value)| *key != "prefix" && !value.is_null())
    };
    if kinds().count() != 1 {
        let detail = "must specify exactly one source";
        causes.push(Cause::invalid(field, &json!(""), detail));
    }
    for (kind, reference) in kinds() {
        let field = format!("{field}.{kind}");
        let has_key = ["configMapKeyRef", "secretKeyRef"].contains(&kind.as_str());
        let has_name = has_key || ["configMapRef", "secretRef"].contains(&kind.as_str());
        if has_name && text(reference, &["name"]).is_empty() {
            causes.push(Cause::required(format!("{field}.name"), ""));
        }
        if has_key {
            check_key(&reference["key"], format!("{field}.key"), causes);
        }
    }
}

fn is_variable_name(name: &str) -> bool {
    !name.contains('=') && name.bytes().all(|byte| (b' '..=b'~').contains(&byte))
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
        } else if !is_variable_name(name) {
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
        if !variable["valueFrom"].is_null() {
            validate_source(
                &variable["valueFrom"],
                &format!("{field}.valueFrom"),
                causes,
            );
        }
    }
    for (index, source) in items(&container["envFrom"]).iter().enumerate() {
        let field = format!("{field}.envFrom[{index}]");
        if !is_variable_name(text(source, &["prefix"])) {
            causes.push(Cause::invalid(
                format!("{field}.prefix"),
                &source["prefix"],
                "must consist only of printable ASCII characters other than '='",
            ));
        }
        validate_source(source, &field, causes);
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
        for key in ["subPath", "subPathExpr"] {
            if let Err(detail) = check_sub_path(text(mount, &[key])) {
                causes.push(Cause::invalid(
                    format!("{field}.{key}"),
                    &mount[key],
                    detail,
                ));
            }
        }
        if ["subPath", "subPathExpr"]
            .iter()
            .all(|key| !text(mount, &[key]).is_empty())
        {
            let detail = "subPathExpr and subPath are mutually exclusive";
            let field = format!("{field}.subPathExpr");
            causes.push(Cause::invalid(field, &mount["subPathExpr"], detail));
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

/// Check probes and hooks. Init containers that end cannot have any.
fn validate_health(container: &Value, field: &str, ends: bool, causes: &mut Vec<Cause>) {
    for (list, keys) in [
        ("", &["livenessProbe", "readinessProbe", "startupProbe"][..]),
        ("lifecycle", &["postStart", "preStop"]),
    ] {
        for key in keys {
            let path: Vec<_> = [list, key]
                .into_iter()
                .filter(|key| !key.is_empty())
                .collect();
            let handler = at(container, &path);
            let field = format!("{field}.{}", path.join("."));
            if handler.is_null() {
                continue;
            }
            if ends {
                let detail = "may not be set for init containers without restartPolicy=Always";
                causes.push(Cause::forbidden(field, detail));
                continue;
            }
            validate_handler(handler, &field, list.is_empty(), causes);
            not_negative(handler, "initialDelaySeconds", &field, causes);
            for key in [
                "timeoutSeconds",
                "periodSeconds",
                "successThreshold",
                "failureThreshold",
                "terminationGracePeriodSeconds",
            ] {
                at_least_one(handler, key, &field, causes);
            }
            let threshold = &handler["successThreshold"];
            if *key != "readinessProbe" && threshold.as_i64().is_some_and(|count| count > 1) {
                let field = format!("{field}.successThreshold");
                causes.push(Cause::invalid(field, threshold, "must be 1"));
            }
        }
    }
}

fn validate_handler(handler: &Value, field: &str, is_probe: bool, causes: &mut Vec<Cause>) {
    let kinds: &[&str] = if is_probe {
        &["exec", "httpGet", "tcpSocket", "grpc"]
    } else {
        &["exec", "httpGet", "sleep"]
    };
    let used: Vec<_> = kinds
        .iter()
        .filter(|kind| !handler[**kind].is_null())
        .collect();
    match used.as_slice() {
        [single] => {
            let field = format!("{field}.{single}");
            let action = &handler[**single];
            if **single == "exec" && items(&action["command"]).is_empty() {
                causes.push(Cause::required(format!("{field}.command"), ""));
            }
            if ["httpGet", "tcpSocket", "grpc"].contains(single) {
                let port = &action["port"];
                let is_valid = match port.as_i64() {
                    Some(number) => (1..=65535).contains(&number),
                    None => port.as_str().is_some_and(|name| !name.is_empty()),
                };
                if !is_valid {
                    let detail = "must be between 1 and 65535, or the name of a port";
                    causes.push(Cause::invalid(format!("{field}.port"), port, detail));
                }
            }
        }
        _ => {
            let detail = format!("must specify exactly one of {}", kinds.join(", "));
            causes.push(Cause::required(field, &detail));
        }
    }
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
    // Whoever holds back a Pod can also limit where it runs.
    let gates = items(&old["schedulingGates"]);
    let is_gated = !gates.is_empty();
    let gates_kept = items(&spec["schedulingGates"])
        .iter()
        .all(|gate| gates.contains(gate));
    let labels = |spec: &Value| {
        spec["nodeSelector"]
            .as_object()
            .cloned()
            .unwrap_or_default()
    };
    let selector = labels(&spec);
    let selector_kept = labels(old)
        .iter()
        .all(|(key, value)| selector.get(key) == Some(value));
    for (key, is_permitted) in [
        ("schedulingGates", gates_kept),
        ("nodeSelector", is_gated && selector_kept),
    ] {
        if is_permitted && let Some(fields) = spec.as_object_mut() {
            match old.get(key) {
                Some(value) => fields.insert(key.to_owned(), value.clone()),
                None => fields.remove(key),
            };
        }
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

/// The requests that a Pod holds on its node. During a resize, the node can still grant the old
/// amounts, which are in the status, so the larger of both counts, as upstream.
pub(crate) fn reserved(pod: &Value) -> HashMap<String, f64> {
    let mut larger = pod.clone();
    let status = at(pod, &["status"]);
    // The node does not grant a resize that does not fit, so it holds only what it granted.
    // Only a decision about the current generation counts: a newer resize can fit.
    let generation = &pod["metadata"]["generation"];
    let is_infeasible = items(&status["conditions"]).iter().any(|condition| {
        condition["type"] == "PodResizePending"
            && condition["reason"] == "Infeasible"
            && condition["observedGeneration"] == *generation
    });
    for (list, statuses) in [
        ("containers", "containerStatuses"),
        ("initContainers", "initContainerStatuses"),
    ] {
        for container in list_mut(&mut larger["spec"], list) {
            let granted = items(&status[statuses])
                .iter()
                .find(|status| status["name"] == container["name"])
                .and_then(|status| status["allocatedResources"].as_object());
            if is_infeasible && let Some(granted) = granted {
                container["resources"]["requests"] = Value::Object(granted.clone());
                continue;
            }
            for (resource, amount) in granted.into_iter().flatten() {
                let present = quantity(&container["resources"]["requests"][resource]);
                if quantity(amount) > present {
                    container["resources"]["requests"][resource] = amount.clone();
                }
            }
        }
    }
    totals(&larger, "requests")
}

/// The `requests` or `limits` of a Pod: the sum of its containers, or the largest init container.
pub(crate) fn totals(pod: &Value, kind: &str) -> HashMap<String, f64> {
    let amounts = |container: &Value| -> Vec<(String, f64)> {
        let amounts = at(container, &["resources", kind]).as_object();
        let amounts = amounts.into_iter().flatten();
        amounts
            .filter_map(|(resource, amount)| Some((resource.clone(), quantity(amount)?)))
            .collect()
    };
    let mut total: HashMap<String, f64> = HashMap::new();
    for container in items(at(pod, &["spec", "containers"])) {
        for (resource, amount) in amounts(container) {
            *total.entry(resource).or_default() += amount;
        }
    }
    // Sidecars are init containers that keep running, before and next to the others.
    let mut sidecars: HashMap<String, f64> = HashMap::new();
    let mut peak: HashMap<String, f64> = HashMap::new();
    for container in items(at(pod, &["spec", "initContainers"])) {
        let is_sidecar = container["restartPolicy"] == "Always";
        for (resource, amount) in amounts(container) {
            let running = sidecars.entry(resource.clone()).or_default();
            let needed = *running + amount;
            if is_sidecar {
                *running = needed;
            }
            let peak = peak.entry(resource).or_default();
            *peak = peak.max(needed);
        }
    }
    for (resource, amount) in sidecars {
        *total.entry(resource).or_default() += amount;
    }
    for (resource, amount) in peak {
        let total = total.entry(resource).or_default();
        *total = total.max(amount);
    }
    for (resource, amount) in at(pod, &["spec", "overhead"])
        .as_object()
        .into_iter()
        .flatten()
    {
        *total.entry(resource.clone()).or_default() += quantity(amount).unwrap_or(0.0);
    }
    total
}

/// The quality of service class, which decides which Pods are evicted first.
pub(super) fn qos_class(pod: &Value) -> &'static str {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containers_use_claims_of_the_pod() {
        let spec = json!({
            "containers": [{"name": "main", "resources": {"claims": [{"name": "gpu"}, {"name": "tpu"}]}}],
            "resourceClaims": [
                {"name": "gpu", "resourceClaimTemplateName": "gpus"},
                {"name": "both", "resourceClaimName": "a", "resourceClaimTemplateName": "b"},
            ],
        });
        let mut causes = Vec::new();
        validate_claims(&spec, "spec", &mut causes);
        let fields: Vec<_> = causes.into_iter().map(|cause| cause.field).collect();
        assert_eq!(
            fields,
            [
                "spec.resourceClaims[1]",
                "spec.containers[0].resources.claims[1].name"
            ]
        );
    }

    #[test]
    fn trust_bundles_stay_inside_their_volume() {
        let check = |source: Value| {
            let volume =
                json!({"name": "ca", "projected": {"sources": [{"clusterTrustBundle": source}]}});
            let mut causes = Vec::new();
            validate_volume(&volume, "spec.volumes[0]", &mut causes);
            causes
                .into_iter()
                .map(|cause| cause.field)
                .collect::<Vec<_>>()
        };
        let field = "spec.volumes[0].projected.sources[0].clusterTrustBundle";
        assert!(check(json!({"name": "a", "path": "ca.pem"})).is_empty());
        let signer = json!({"signerName": "example.com/x", "labelSelector": {}, "path": "ca.pem"});
        assert!(check(signer).is_empty());
        let escape = json!({"signerName": "example.com/x", "path": "../../etc/shadow"});
        assert_eq!(check(escape), [format!("{field}.path")]);
        assert_eq!(
            check(json!({"path": "ca.pem", "labelSelector": {}})),
            [field]
        );
        let both = json!({"name": "a", "signerName": "example.com/x", "path": "ca.pem"});
        assert_eq!(check(both), [field]);
        let selector = json!({"name": "a", "labelSelector": {}, "path": "ca.pem"});
        assert_eq!(check(selector), [format!("{field}.labelSelector")]);
    }

    #[test]
    fn only_the_latest_images_are_pulled_every_time() {
        for (image, policy) in [
            ("busybox", "Always"),
            ("busybox:latest", "Always"),
            ("registry:5000/busybox", "Always"),
            ("busybox:latest@sha256:abc", "Always"),
            ("busybox:1.36", "IfNotPresent"),
            ("registry:5000/busybox:1.36", "IfNotPresent"),
            ("busybox@sha256:abc", "IfNotPresent"),
            ("", "IfNotPresent"),
        ] {
            assert_eq!(pull_policy(image), policy, "{image}");
        }
        let mut volume = json!({"name": "data", "image": {"reference": "busybox:1.36"}});
        set_volume_defaults(&mut volume);
        assert_eq!(volume["image"]["pullPolicy"], "IfNotPresent");
    }

    #[test]
    fn pods_need_the_images_of_their_volumes() {
        let spec = json!({"volumes": [
            {"name": "a", "image": {"reference": "busybox:1.36"}},
            {"name": "b", "image": {"pullPolicy": "IfNotPresent"}},
        ]});
        let mut causes = Vec::new();
        for (index, volume) in items(&spec["volumes"]).iter().enumerate() {
            validate_volume(volume, &format!("spec.volumes[{index}]"), &mut causes);
        }
        // Templates can leave the image open.
        assert!(causes.is_empty());
        validate_new_pod(&spec, &mut causes);
        let fields: Vec<_> = causes.into_iter().map(|cause| cause.field).collect();
        assert_eq!(fields, ["spec.volumes[1].image.reference"]);
        let wrong = json!({"name": "a", "image": {"reference": "a", "pullPolicy": "Sometimes"}});
        let mut causes = Vec::new();
        validate_volume(&wrong, "spec.volumes[0]", &mut causes);
        let fields: Vec<_> = causes.into_iter().map(|cause| cause.field).collect();
        assert_eq!(fields, ["spec.volumes[0].image.pullPolicy"]);
    }

    #[test]
    fn nodes_hold_what_they_granted() {
        let mut pod = json!({
            "metadata": {"generation": 2},
            "spec": {"containers": [{"name": "a", "resources": {"requests": {"cpu": "1"}}}]},
            "status": {"containerStatuses": [{"name": "a", "allocatedResources": {"cpu": "2"}}]},
        });
        // A smaller resize is not applied yet: the larger amount counts.
        assert_eq!(reserved(&pod).get("cpu"), Some(&2.0));
        pod["spec"]["containers"][0]["resources"]["requests"]["cpu"] = "100".into();
        assert_eq!(reserved(&pod).get("cpu"), Some(&100.0));
        let infeasible =
            json!({"type": "PodResizePending", "reason": "Infeasible", "observedGeneration": 2});
        pod["status"]["conditions"] = json!([infeasible]);
        assert_eq!(reserved(&pod).get("cpu"), Some(&2.0));
        // A newer resize can fit.
        pod["metadata"]["generation"] = 3.into();
        assert_eq!(reserved(&pod).get("cpu"), Some(&100.0));
    }
}
