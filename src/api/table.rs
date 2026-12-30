//! Tables for `kubectl get`.

use serde_json::{Value, json};
use time::OffsetDateTime;

use super::autoscaling::describe_metrics;
use super::autoscaling_v1;
use super::configuration::count;
use super::custom::Column;
use super::document::{at, is_deleting, items, name, parse_timestamp, text};
use super::networking::is_default_class;
use super::resource::{DEPLOYMENTS, Resource};
use super::selector::{format_selector, selector_of};
use super::storage::{self, USED_ANNOTATION, access_modes};
use super::workload::containers;

/// What each row carries besides its cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowObject {
    Nothing,
    Metadata,
    Full,
}

/// Convert objects to a table of the group `meta.k8s.io`.
pub fn table(
    resource: &Resource,
    objects: &[Value],
    metadata: Value,
    row_object: RowObject,
) -> Value {
    let columns: &[(&str, &str, u8)] = match resource.kind {
        _ if resource.custom.is_some() => &[("Name", "string", 0), ("Age", "string", 0)],
        "Pod" => &[
            ("Name", "string", 0),
            ("Ready", "string", 0),
            ("Status", "string", 0),
            ("Restarts", "string", 0),
            ("Age", "string", 0),
            ("IP", "string", 1),
            ("Node", "string", 1),
            ("Nominated Node", "string", 1),
            ("Readiness Gates", "string", 1),
        ],
        "Node" => &[
            ("Name", "string", 0),
            ("Status", "string", 0),
            ("Roles", "string", 0),
            ("Age", "string", 0),
            ("Version", "string", 0),
            ("Internal-IP", "string", 1),
        ],
        "Event" => &[
            ("Last Seen", "string", 0),
            ("Type", "string", 0),
            ("Reason", "string", 0),
            ("Object", "string", 0),
            ("Message", "string", 0),
            ("Count", "integer", 1),
            ("Name", "string", 1),
        ],
        "Deployment" => &[
            ("Name", "string", 0),
            ("Ready", "string", 0),
            ("Up-to-date", "integer", 0),
            ("Available", "integer", 0),
            ("Age", "string", 0),
            ("Containers", "string", 1),
            ("Images", "string", 1),
            ("Selector", "string", 1),
        ],
        "ReplicaSet" | "ReplicationController" => &[
            ("Name", "string", 0),
            ("Desired", "integer", 0),
            ("Current", "integer", 0),
            ("Ready", "integer", 0),
            ("Age", "string", 0),
            ("Containers", "string", 1),
            ("Images", "string", 1),
            ("Selector", "string", 1),
        ],
        "Service" => &[
            ("Name", "string", 0),
            ("Type", "string", 0),
            ("Cluster-IP", "string", 0),
            ("External-IP", "string", 0),
            ("Port(s)", "string", 0),
            ("Age", "string", 0),
            ("Selector", "string", 1),
        ],
        "Endpoints" => &[
            ("Name", "string", 0),
            ("Endpoints", "string", 0),
            ("Age", "string", 0),
        ],
        "EndpointSlice" => &[
            ("Name", "string", 0),
            ("AddressType", "string", 0),
            ("Ports", "string", 0),
            ("Endpoints", "string", 0),
            ("Age", "string", 0),
        ],
        "StatefulSet" => &[
            ("Name", "string", 0),
            ("Ready", "string", 0),
            ("Age", "string", 0),
            ("Containers", "string", 1),
            ("Images", "string", 1),
        ],
        "DaemonSet" => &[
            ("Name", "string", 0),
            ("Desired", "integer", 0),
            ("Current", "integer", 0),
            ("Ready", "integer", 0),
            ("Up-to-date", "integer", 0),
            ("Available", "integer", 0),
            ("Node Selector", "string", 0),
            ("Age", "string", 0),
            ("Containers", "string", 1),
            ("Images", "string", 1),
            ("Selector", "string", 1),
        ],
        "ControllerRevision" => &[
            ("Name", "string", 0),
            ("Controller", "string", 0),
            ("Revision", "integer", 0),
            ("Age", "string", 0),
        ],
        "Job" => &[
            ("Name", "string", 0),
            ("Status", "string", 0),
            ("Completions", "string", 0),
            ("Duration", "string", 0),
            ("Age", "string", 0),
            ("Containers", "string", 1),
            ("Images", "string", 1),
            ("Selector", "string", 1),
        ],
        "CronJob" => &[
            ("Name", "string", 0),
            ("Schedule", "string", 0),
            ("Timezone", "string", 0),
            ("Suspend", "boolean", 0),
            ("Active", "integer", 0),
            ("Last Schedule", "string", 0),
            ("Age", "string", 0),
            ("Containers", "string", 1),
            ("Images", "string", 1),
            ("Selector", "string", 1),
        ],
        "Lease" => &[
            ("Name", "string", 0),
            ("Holder", "string", 0),
            ("Age", "string", 0),
        ],
        "Namespace" => &[
            ("Name", "string", 0),
            ("Status", "string", 0),
            ("Age", "string", 0),
        ],
        "ConfigMap" => &[
            ("Name", "string", 0),
            ("Data", "integer", 0),
            ("Age", "string", 0),
        ],
        "HorizontalPodAutoscaler" => &[
            ("Name", "string", 0),
            ("Reference", "string", 0),
            ("Targets", "string", 0),
            ("MinPods", "string", 0),
            ("MaxPods", "string", 0),
            ("Replicas", "string", 0),
            ("Age", "string", 0),
        ],
        "HelmChart" => &[
            ("Name", "string", 0),
            ("Chart", "string", 0),
            ("Version", "string", 0),
            ("Target", "string", 0),
            ("Revision", "string", 0),
            ("Ready", "string", 0),
            ("Age", "string", 0),
            ("App Version", "string", 1),
            ("Message", "string", 1),
        ],
        "PodDisruptionBudget" => &[
            ("Name", "string", 0),
            ("Min Available", "string", 0),
            ("Max Unavailable", "string", 0),
            ("Allowed Disruptions", "integer", 0),
            ("Age", "string", 0),
        ],
        "ResourceQuota" => &[
            ("Name", "string", 0),
            ("Request", "string", 0),
            ("Limit", "string", 0),
            ("Age", "string", 0),
        ],
        "PriorityClass" => &[
            ("Name", "string", 0),
            ("Value", "integer", 0),
            ("Global-Default", "boolean", 0),
            ("Age", "string", 0),
            ("PreemptionPolicy", "string", 0),
        ],
        "PodTemplate" => &[
            ("Name", "string", 0),
            ("Containers", "string", 0),
            ("Images", "string", 0),
            ("Pod Labels", "string", 0),
        ],
        "Ingress" => &[
            ("Name", "string", 0),
            ("Class", "string", 0),
            ("Hosts", "string", 0),
            ("Address", "string", 0),
            ("Ports", "string", 0),
            ("Age", "string", 0),
        ],
        "IngressClass" => &[
            ("Name", "string", 0),
            ("Controller", "string", 0),
            ("Parameters", "string", 0),
            ("Age", "string", 0),
        ],
        "NetworkPolicy" => &[
            ("Name", "string", 0),
            ("Pod-Selector", "string", 0),
            ("Age", "string", 0),
        ],
        "ServiceCIDR" => &[
            ("Name", "string", 0),
            ("CIDRs", "string", 0),
            ("Age", "string", 0),
        ],
        "IPAddress" => &[
            ("Name", "string", 0),
            ("ParentRef", "string", 0),
            ("Age", "string", 0),
        ],
        "PersistentVolume" => &[
            ("Name", "string", 0),
            ("Capacity", "string", 0),
            ("Access Modes", "string", 0),
            ("Reclaim Policy", "string", 0),
            ("Status", "string", 0),
            ("Claim", "string", 0),
            ("StorageClass", "string", 0),
            ("VolumeAttributesClass", "string", 0),
            ("Reason", "string", 0),
            ("Age", "string", 0),
            ("VolumeMode", "string", 1),
        ],
        "PersistentVolumeClaim" => &[
            ("Name", "string", 0),
            ("Status", "string", 0),
            ("Volume", "string", 0),
            ("Capacity", "string", 0),
            ("Access Modes", "string", 0),
            ("StorageClass", "string", 0),
            ("VolumeAttributesClass", "string", 0),
            ("Age", "string", 0),
            ("VolumeMode", "string", 1),
            ("Used", "string", 1),
        ],
        "StorageClass" => &[
            ("Name", "string", 0),
            ("Provisioner", "string", 0),
            ("ReclaimPolicy", "string", 0),
            ("VolumeBindingMode", "string", 0),
            ("AllowVolumeExpansion", "boolean", 0),
            ("Age", "string", 0),
        ],
        "VolumeAttachment" => &[
            ("Name", "string", 0),
            ("Attacher", "string", 0),
            ("PV", "string", 0),
            ("Node", "string", 0),
            ("Attached", "boolean", 0),
            ("Age", "string", 0),
        ],
        "VolumeAttributesClass" => &[
            ("Name", "string", 0),
            ("DriverName", "string", 0),
            ("Age", "string", 0),
        ],
        "CSIDriver" => &[
            ("Name", "string", 0),
            ("AttachRequired", "boolean", 0),
            ("PodInfoOnMount", "boolean", 0),
            ("StorageCapacity", "boolean", 0),
            ("TokenRequests", "string", 0),
            ("RequiresRepublish", "boolean", 0),
            ("Modes", "string", 0),
            ("Age", "string", 0),
        ],
        "CSINode" => &[
            ("Name", "string", 0),
            ("Drivers", "integer", 0),
            ("Age", "string", 0),
        ],
        "ValidatingAdmissionPolicy" => &[
            ("Name", "string", 0),
            ("Validations", "integer", 0),
            ("ParamKind", "string", 0),
            ("Age", "string", 0),
        ],
        "MutatingAdmissionPolicy" => &[
            ("Name", "string", 0),
            ("Mutations", "integer", 0),
            ("ParamKind", "string", 0),
            ("Age", "string", 0),
        ],
        "MutatingAdmissionPolicyBinding" | "ValidatingAdmissionPolicyBinding" => &[
            ("Name", "string", 0),
            ("PolicyName", "string", 0),
            ("ParamRef", "string", 0),
            ("Age", "string", 0),
        ],
        "MutatingWebhookConfiguration" | "ValidatingWebhookConfiguration" => &[
            ("Name", "string", 0),
            ("Webhooks", "integer", 0),
            ("Age", "string", 0),
        ],
        "FlowSchema" => &[
            ("Name", "string", 0),
            ("PriorityLevel", "string", 0),
            ("MatchingPrecedence", "string", 0),
            ("DistinguisherMethod", "string", 0),
            ("Age", "string", 0),
        ],
        "PriorityLevelConfiguration" => &[
            ("Name", "string", 0),
            ("Type", "string", 0),
            ("NominalConcurrencyShares", "string", 0),
            ("Queues", "string", 0),
            ("HandSize", "string", 0),
            ("QueueLengthLimit", "string", 0),
            ("Age", "string", 0),
        ],
        "APIService" => &[
            ("Name", "string", 0),
            ("Service", "string", 0),
            ("Available", "string", 0),
            ("Age", "string", 0),
        ],
        "RuntimeClass" => &[
            ("Name", "string", 0),
            ("Handler", "string", 0),
            ("Age", "string", 0),
        ],
        "ClusterRole" | "Role" | "LimitRange" | "CustomResourceDefinition" => {
            &[("Name", "string", 0), ("Created At", "string", 0)]
        }
        "ClusterRoleBinding" | "RoleBinding" => &[
            ("Name", "string", 0),
            ("Role", "string", 0),
            ("Age", "string", 0),
            ("Users", "string", 1),
            ("Groups", "string", 1),
            ("ServiceAccounts", "string", 1),
        ],
        "ServiceAccount" => &[
            ("Name", "string", 0),
            ("Secrets", "integer", 0),
            ("Age", "string", 0),
        ],
        "Secret" => &[
            ("Name", "string", 0),
            ("Type", "string", 0),
            ("Data", "integer", 0),
            ("Age", "string", 0),
        ],
        _ => &[("Name", "string", 0), ("Age", "string", 0)],
    };
    let custom = resource.custom.as_ref().map(|custom| &custom.columns);
    let columns = columns.iter().map(|(title, kind, priority)| {
        json!({
            "name": title,
            "type": kind,
            "format": if *title == "Name" { "name" } else { "" },
            "description": "",
            "priority": priority,
        })
    });
    let mut columns: Vec<_> = columns.collect();
    if let Some(custom) = custom.filter(|custom| !custom.is_empty()) {
        columns.truncate(1);
        columns.extend(custom.iter().map(|column| {
            json!({
                "name": column.name,
                "type": column.kind,
                "format": column.format,
                "description": column.description,
                "priority": column.priority,
            })
        }));
    }
    let now = OffsetDateTime::now_utc();
    let rows: Vec<_> = objects
        .iter()
        .map(|object| {
            let age = age(text(object, &["metadata", "creationTimestamp"]), now);
            let cells = match resource.kind {
                _ if custom.is_some_and(|columns| !columns.is_empty()) => {
                    let columns = custom.into_iter().flatten();
                    let cells = columns.map(|column| custom_cell(column, object, now));
                    std::iter::once(name(object).into()).chain(cells).collect()
                }
                _ if custom.is_some() => json!([name(object), age]),
                "Event" => event_cells(object, now),
                "Deployment" | "ReplicaSet" | "ReplicationController" => {
                    workload_cells(resource, object, age)
                }
                "Service" => service_cells(object, age),
                "Endpoints" => json!([name(object), endpoints_cell(object), age]),
                "EndpointSlice" => slice_cells(object, age),
                "StatefulSet" => {
                    let [names, images] = containers(object);
                    let ready = at(object, &["status", "readyReplicas"]).as_i64();
                    let wanted = &object["spec"]["replicas"];
                    let ready = format!("{}/{wanted}", ready.unwrap_or(0));
                    json!([name(object), ready, age, names, images])
                }
                "DaemonSet" => daemon_set_cells(object, age),
                "ControllerRevision" => revision_cells(object, age),
                "Job" => job_cells(object, age, now),
                "CronJob" => cron_job_cells(object, age, now),
                "Lease" => {
                    json!([name(object), text(object, &["spec", "holderIdentity"]), age])
                }
                "Pod" => pod_cells(object, age),
                "Node" => node_cells(object, age),
                "Namespace" => {
                    json!([name(object), text(object, &["status", "phase"]), age])
                }
                "ConfigMap" => json!([name(object), count(object), age]),
                "HorizontalPodAutoscaler" => {
                    let spec = &object["spec"];
                    let target = |key: &str| text(spec, &["scaleTargetRef", key]);
                    json!([
                        name(object),
                        format!("{}/{}", target("kind"), target("name")),
                        describe_metrics(&autoscaling_v1::as_stored(object)),
                        spec["minReplicas"].to_string(),
                        spec["maxReplicas"],
                        at(object, &["status", "currentReplicas"])
                            .as_i64()
                            .unwrap_or(0),
                        age,
                    ])
                }
                "HelmChart" => {
                    let status = &object["status"];
                    let mut conditions = items(&status["conditions"]).iter();
                    let ready = conditions.find(|condition| condition["type"] == "Ready");
                    let ready = ready.unwrap_or(&Value::Null);
                    json!([
                        name(object),
                        text(object, &["spec", "chart"]),
                        text(status, &["chartVersion"]),
                        text(object, &["spec", "targetNamespace"]),
                        status["revision"].as_i64().map(|number| number.to_string()),
                        text(ready, &["status"]),
                        age,
                        text(status, &["appVersion"]),
                        text(ready, &["message"]),
                    ])
                }
                "PodDisruptionBudget" => {
                    let limit = |key: &str| match at(object, &["spec", key]) {
                        Value::Null => "N/A".to_owned(),
                        Value::String(text) => text.clone(),
                        number => number.to_string(),
                    };
                    let (least, most) = (limit("minAvailable"), limit("maxUnavailable"));
                    let allowed = &object["status"]["disruptionsAllowed"];
                    json!([name(object), least, most, allowed, age])
                }
                "ResourceQuota" => {
                    let [requests, limits] = quota_cells(object);
                    json!([name(object), requests, limits, age])
                }
                "PriorityClass" => {
                    let is_default = object["globalDefault"] == true;
                    let policy = &object["preemptionPolicy"];
                    json!([name(object), object["value"], is_default, age, policy])
                }
                "PodTemplate" => pod_template_cells(object),
                "Ingress" => ingress_cells(object, age),
                "IngressClass" => ingress_class_cells(object, age),
                "NetworkPolicy" => {
                    let selector = format_selector(at(object, &["spec", "podSelector"]));
                    let selector = if selector.is_empty() {
                        "<none>"
                    } else {
                        &selector
                    };
                    json!([name(object), selector, age])
                }
                "ServiceCIDR" => {
                    json!([name(object), join(at(object, &["spec", "cidrs"])), age])
                }
                "IPAddress" => {
                    let parent = |key: &str| text(object, &["spec", "parentRef", key]);
                    let parts = ["group", "resource", "namespace", "name"].map(parent);
                    let parts: Vec<_> = parts.into_iter().filter(|part| !part.is_empty()).collect();
                    json!([name(object), parts.join("/"), age])
                }
                "PersistentVolume" => volume_cells(object, age),
                "PersistentVolumeClaim" => claim_cells(object, age),
                "StorageClass" => storage_class_cells(object, age),
                "VolumeAttachment" => {
                    let volume = text(object, &["spec", "source", "persistentVolumeName"]);
                    let (attacher, node) =
                        (&object["spec"]["attacher"], &object["spec"]["nodeName"]);
                    let is_attached = at(object, &["status", "attached"]) == true;
                    json!([name(object), attacher, volume, node, is_attached, age])
                }
                "VolumeAttributesClass" => json!([name(object), object["driverName"], age]),
                "CSIDriver" => csi_driver_cells(object, age),
                "CSINode" => {
                    let drivers = items(at(object, &["spec", "drivers"])).len();
                    json!([name(object), drivers, age])
                }
                "MutatingAdmissionPolicy" => policy_cells(object, "mutations", age),
                "ValidatingAdmissionPolicy" => policy_cells(object, "validations", age),
                "MutatingAdmissionPolicyBinding" | "ValidatingAdmissionPolicyBinding" => {
                    let params = &object["spec"]["paramRef"];
                    let params = match (text(params, &["namespace"]), text(params, &["name"])) {
                        _ if params.is_null() => "<unset>".to_owned(),
                        (namespace, "") => format!("{namespace}/*"),
                        ("", name) => name.to_owned(),
                        (namespace, name) => format!("{namespace}/{name}"),
                    };
                    json!([name(object), object["spec"]["policyName"], params, age])
                }
                "MutatingWebhookConfiguration" | "ValidatingWebhookConfiguration" => {
                    json!([name(object), items(&object["webhooks"]).len(), age])
                }
                "FlowSchema" => {
                    let spec = &object["spec"];
                    let method = &spec["distinguisherMethod"]["type"];
                    json!([
                        name(object),
                        spec["priorityLevelConfiguration"]["name"],
                        spec["matchingPrecedence"].to_string(),
                        method.as_str().unwrap_or("<none>"),
                        age,
                    ])
                }
                "PriorityLevelConfiguration" => {
                    let limited = &object["spec"]["limited"];
                    let queuing = &limited["limitResponse"]["queuing"];
                    let number = |value: &Value| match value.as_i64() {
                        Some(number) => number.to_string(),
                        None => "<none>".to_owned(),
                    };
                    json!([
                        name(object),
                        object["spec"]["type"],
                        number(&limited["nominalConcurrencyShares"]),
                        number(&queuing["queues"]),
                        number(&queuing["handSize"]),
                        number(&queuing["queueLengthLimit"]),
                        age,
                    ])
                }
                "APIService" => api_service_cells(object, age),
                "RuntimeClass" => json!([name(object), object["handler"], age]),
                "ClusterRole" | "Role" | "LimitRange" | "CustomResourceDefinition" => {
                    json!([name(object), object["metadata"]["creationTimestamp"]])
                }
                "ClusterRoleBinding" | "RoleBinding" => binding_cells(object, age),
                "ServiceAccount" => {
                    json!([name(object), items(&object["secrets"]).len(), age])
                }
                "Secret" => json!([name(object), object["type"], count(object), age]),
                _ => json!([name(object), age]),
            };
            let object = match row_object {
                RowObject::Nothing => Value::Null,
                RowObject::Metadata => json!({
                    "kind": "PartialObjectMetadata",
                    "apiVersion": "meta.k8s.io/v1",
                    "metadata": object["metadata"],
                }),
                RowObject::Full => object.clone(),
            };
            json!({"cells": cells, "object": object})
        })
        .collect();
    json!({
        "kind": "Table",
        "apiVersion": "meta.k8s.io/v1",
        "metadata": metadata,
        "columnDefinitions": columns,
        "rows": rows,
    })
}

fn api_service_cells(object: &Value, age: String) -> Value {
    let service = &object["spec"]["service"];
    let service = if service.is_null() {
        "Local".to_owned()
    } else {
        format!(
            "{}/{}",
            text(service, &["namespace"]),
            text(service, &["name"])
        )
    };
    let mut conditions = items(at(object, &["status", "conditions"])).iter();
    let condition = conditions.find(|condition| condition["type"] == "Available");
    let available = condition.map_or_else(
        || "Unknown".to_owned(),
        |condition| match (text(condition, &["status"]), text(condition, &["reason"])) {
            ("True", _) => "True".to_owned(),
            (status, reason) => format!("{status} ({reason})"),
        },
    );
    json!([name(object), service, available, age])
}

fn binding_cells(binding: &Value, age: String) -> Value {
    let role = &binding["roleRef"];
    let role = format!("{}/{}", text(role, &["kind"]), text(role, &["name"]));
    let subjects = |kind: &str| {
        let subjects = items(&binding["subjects"]).iter();
        let subjects = subjects.filter(|subject| subject["kind"] == kind);
        let names: Vec<_> = subjects
            .map(|subject| match text(subject, &["namespace"]) {
                "" => text(subject, &["name"]).to_owned(),
                namespace => format!("{namespace}/{}", text(subject, &["name"])),
            })
            .collect();
        names.join(", ")
    };
    json!([
        name(binding),
        role,
        age,
        subjects("User"),
        subjects("Group"),
        subjects("ServiceAccount"),
    ])
}

/// What `text` returns for a field, or a word for a field that has no value.
fn or_unset(text: &str) -> &str {
    if text.is_empty() { "<unset>" } else { text }
}

fn phase(object: &Value) -> &str {
    if is_deleting(object) {
        "Terminating"
    } else {
        text(object, &["status", "phase"])
    }
}

fn volume_cells(volume: &Value, age: String) -> Value {
    let spec = &volume["spec"];
    let claim = match at(spec, &["claimRef"]) {
        Value::Null => String::new(),
        claim => format!("{}/{}", text(claim, &["namespace"]), text(claim, &["name"])),
    };
    json!([
        name(volume),
        at(spec, &["capacity", "storage"]),
        access_modes(&spec["accessModes"]),
        spec["persistentVolumeReclaimPolicy"],
        phase(volume),
        claim,
        text(spec, &["storageClassName"]),
        or_unset(text(spec, &["volumeAttributesClassName"])),
        text(volume, &["status", "reason"]),
        age,
        or_unset(text(spec, &["volumeMode"])),
    ])
}

fn claim_cells(claim: &Value, age: String) -> Value {
    let (spec, status) = (&claim["spec"], &claim["status"]);
    json!([
        name(claim),
        phase(claim),
        text(spec, &["volumeName"]),
        text(status, &["capacity", "storage"]),
        access_modes(&status["accessModes"]),
        text(spec, &["storageClassName"]),
        or_unset(text(spec, &["volumeAttributesClassName"])),
        age,
        or_unset(text(spec, &["volumeMode"])),
        match text(claim, &["metadata", "annotations", USED_ANNOTATION]) {
            "" => "<unknown>",
            used => used,
        },
    ])
}

fn storage_class_cells(class: &Value, age: String) -> Value {
    let suffix = if storage::is_default_class(class) {
        " (default)"
    } else {
        ""
    };
    json!([
        format!("{}{suffix}", name(class)),
        class["provisioner"],
        class["reclaimPolicy"],
        class["volumeBindingMode"],
        class["allowVolumeExpansion"] == true,
        age,
    ])
}

fn policy_cells(policy: &Value, list: &str, age: String) -> Value {
    let kind = &policy["spec"]["paramKind"];
    let kind = match kind.is_null() {
        true => "<unset>".to_owned(),
        false => format!("{}/{}", text(kind, &["apiVersion"]), text(kind, &["kind"])),
    };
    json!([name(policy), items(&policy["spec"][list]).len(), kind, age])
}

fn csi_driver_cells(driver: &Value, age: String) -> Value {
    let spec = &driver["spec"];
    let audiences: Vec<_> = items(&spec["tokenRequests"])
        .iter()
        .map(|request| text(request, &["audience"]))
        .collect();
    json!([
        name(driver),
        spec["attachRequired"] == true,
        spec["podInfoOnMount"] == true,
        spec["storageCapacity"] == true,
        or_unset(&audiences.join(",")),
        spec["requiresRepublish"] == true,
        join(&spec["volumeLifecycleModes"]),
        age,
    ])
}

fn or_none(text: &str) -> &str {
    if text.is_empty() { "<none>" } else { text }
}

fn pod_cells(pod: &Value, age: String) -> Value {
    let statuses = items(at(pod, &["status", "containerStatuses"]));
    let ready = statuses
        .iter()
        .filter(|status| status["ready"] == true)
        .count();
    let restarts: i64 = statuses
        .iter()
        .filter_map(|status| status["restartCount"].as_i64())
        .sum();
    // The reason of a waiting or failed container says more than the phase.
    let container_reason = statuses.iter().rev().find_map(|status| {
        ["waiting", "terminated"].iter().find_map(|state| {
            let reason = text(status, &["state", state, "reason"]);
            (!reason.is_empty()).then_some(reason)
        })
    });
    let status = if is_deleting(pod) {
        "Terminating"
    } else if let Some(reason) = container_reason {
        reason
    } else {
        match text(pod, &["status", "reason"]) {
            "" => text(pod, &["status", "phase"]),
            reason => reason,
        }
    };
    json!([
        name(pod),
        format!("{ready}/{}", items(at(pod, &["spec", "containers"])).len()),
        status,
        restarts.to_string(),
        age,
        or_none(text(pod, &["status", "podIP"])),
        or_none(text(pod, &["spec", "nodeName"])),
        or_none(text(pod, &["status", "nominatedNodeName"])),
        "<none>",
    ])
}

fn node_cells(node: &Value, age: String) -> Value {
    let ready = items(at(node, &["status", "conditions"]))
        .iter()
        .find(|condition| condition["type"] == "Ready");
    let mut status = match ready.map(|condition| text(condition, &["status"])) {
        Some("True") => "Ready",
        Some(_) => "NotReady",
        None => "Unknown",
    }
    .to_owned();
    if at(node, &["spec", "unschedulable"]) == true {
        status.push_str(",SchedulingDisabled");
    }
    let labels = at(node, &["metadata", "labels"]).as_object();
    let roles: Vec<_> = labels
        .into_iter()
        .flat_map(|labels| labels.keys())
        .filter_map(|label| label.strip_prefix("node-role.kubernetes.io/"))
        .collect();
    let address = items(at(node, &["status", "addresses"]))
        .iter()
        .find(|address| address["type"] == "InternalIP")
        .map_or("", |address| text(address, &["address"]));
    json!([
        name(node),
        status,
        or_none(&roles.join(",")),
        age,
        text(node, &["status", "nodeInfo", "kubeletVersion"]),
        or_none(address),
    ])
}

fn event_cells(event: &Value, now: OffsetDateTime) -> Value {
    let time = ["lastTimestamp", "eventTime", "firstTimestamp"]
        .iter()
        .map(|key| text(event, &[key]))
        .find(|time| !time.is_empty())
        .unwrap_or_default();
    let object = &event["involvedObject"];
    json!([
        age(time, now),
        event["type"],
        event["reason"],
        format!(
            "{}/{}",
            text(object, &["kind"]).to_lowercase(),
            text(object, &["name"])
        ),
        text(event, &["message"]).trim(),
        event["count"].as_i64().unwrap_or(1),
        name(event),
    ])
}

/// The value in a column that a definition has. Null if the object has none.
fn custom_cell(column: &Column, object: &Value, now: OffsetDateTime) -> Value {
    let found = column.path.find(object);
    let Some(first) = found.first() else {
        return Value::Null;
    };
    match column.kind.as_str() {
        "integer" => first.as_i64().map_or(Value::Null, Value::from),
        "number" if first.is_number() => (*first).clone(),
        "boolean" if first.is_boolean() => (*first).clone(),
        "date" => first
            .as_str()
            .map_or(Value::Null, |time| age(time, now).into()),
        "string" => {
            let texts = found.iter().map(|value| match value {
                Value::String(text) => text.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            });
            texts.collect::<Vec<_>>().join(" ").into()
        }
        _ => Value::Null,
    }
}

fn workload_cells(resource: &Resource, workload: &Value, age: String) -> Value {
    let status = |key: &str| at(workload, &["status", key]).as_i64().unwrap_or(0);
    let desired = at(workload, &["spec", "replicas"]).as_i64().unwrap_or(0);
    let [names, images] = containers(workload);
    let selector = format_selector(&selector_of(workload));
    let name = name(workload);
    let ready = status("readyReplicas");
    if resource.is(&DEPLOYMENTS) {
        let ready = format!("{ready}/{desired}");
        let (updated, available) = (status("updatedReplicas"), status("availableReplicas"));
        json!([
            name, ready, updated, available, age, names, images, selector
        ])
    } else {
        let current = status("replicas");
        json!([name, desired, current, ready, age, names, images, selector])
    }
}

fn join(list: &Value) -> String {
    let texts: Vec<_> = items(list).iter().filter_map(Value::as_str).collect();
    texts.join(",")
}

fn ingress_cells(ingress: &Value, age: String) -> Value {
    let class = match text(ingress, &["spec", "ingressClassName"]) {
        "" => "<none>",
        class => class,
    };
    let rules = items(at(ingress, &["spec", "rules"])).iter();
    let hosts = rules.map(|rule| text(rule, &["host"]));
    let hosts: Vec<_> = hosts.filter(|host| !host.is_empty()).collect();
    let hosts = match hosts.len() {
        0 => "*".to_owned(),
        1..=3 => hosts.join(","),
        count => format!("{} + {} more...", hosts[..3].join(","), count - 3),
    };
    let entries = items(at(ingress, &["status", "loadBalancer", "ingress"])).iter();
    let addresses = entries.map(|entry| match text(entry, &["ip"]) {
        "" => text(entry, &["hostname"]),
        address => address,
    });
    let addresses: Vec<_> = addresses.filter(|address| !address.is_empty()).collect();
    let has_tls = !items(at(ingress, &["spec", "tls"])).is_empty();
    let ports = if has_tls { "80, 443" } else { "80" };
    json!([name(ingress), class, hosts, addresses.join(","), ports, age])
}

fn ingress_class_cells(class: &Value, age: String) -> Value {
    let suffix = if is_default_class(class) {
        " (default)"
    } else {
        ""
    };
    let parameters = at(class, &["spec", "parameters"]);
    let parameters = if parameters.is_null() {
        "<none>".to_owned()
    } else {
        let group = match text(parameters, &["apiGroup"]) {
            "" => String::new(),
            group => format!(".{group}"),
        };
        let (kind, name) = (text(parameters, &["kind"]), text(parameters, &["name"]));
        format!("{kind}{group}/{name}")
    };
    let controller = text(class, &["spec", "controller"]);
    json!([
        format!("{}{suffix}", name(class)),
        controller,
        parameters,
        age
    ])
}

fn pod_template_cells(object: &Value) -> Value {
    let template = &object["template"];
    // Looks like a workload for this purpose.
    let [names, images] = containers(&json!({"spec": {"template": template}}));
    let labels = json!({"matchLabels": template["metadata"]["labels"]});
    json!([name(object), names, images, format_selector(&labels)])
}

/// Join the first values, and say how many others there are.
fn shorten(values: &[String]) -> String {
    let first = values[..values.len().min(3)].join(",");
    match values.len().saturating_sub(3) {
        0 => or_none(&first).to_owned(),
        more => format!("{first} + {more} more..."),
    }
}

fn service_cells(service: &Value, age: String) -> Value {
    let spec = at(service, &["spec"]);
    let kind = text(spec, &["type"]);
    let mut external: Vec<_> = items(at(service, &["status", "loadBalancer", "ingress"]))
        .iter()
        .map(|ingress| match text(ingress, &["ip"]) {
            "" => text(ingress, &["hostname"]),
            address => address,
        })
        .collect();
    external.extend(
        items(at(spec, &["externalIPs"]))
            .iter()
            .filter_map(Value::as_str),
    );
    let external = match kind {
        "ExternalName" => text(spec, &["externalName"]).to_owned(),
        "LoadBalancer" if external.is_empty() => "<pending>".to_owned(),
        _ => or_none(&external.join(",")).to_owned(),
    };
    let ports: Vec<_> = items(at(spec, &["ports"]))
        .iter()
        .map(|port| {
            let protocol = text(port, &["protocol"]);
            match port["nodePort"].as_i64() {
                Some(node_port) => format!("{}:{node_port}/{protocol}", port["port"]),
                None => format!("{}/{protocol}", port["port"]),
            }
        })
        .collect();
    let selector = format_selector(&json!({"matchLabels": at(spec, &["selector"])}));
    json!([
        name(service),
        kind,
        or_none(text(spec, &["clusterIP"])),
        external,
        or_none(&ports.join(",")),
        age,
        or_none(&selector),
    ])
}

fn endpoints_cell(endpoints: &Value) -> String {
    let mut all = Vec::new();
    for subset in items(at(endpoints, &["subsets"])) {
        let ports = items(at(subset, &["ports"]));
        for address in items(at(subset, &["addresses"])) {
            let address = text(address, &["ip"]);
            if ports.is_empty() {
                all.push(address.to_owned());
            }
            let ports = ports
                .iter()
                .map(|port| format!("{address}:{}", port["port"]));
            all.extend(ports);
        }
    }
    shorten(&all)
}

/// The used and allowed amounts of requests and other things, and of limits.
fn quota_cells(quota: &Value) -> [String; 2] {
    let hard = at(quota, &["status", "hard"]).as_object();
    let mut cells = [Vec::new(), Vec::new()];
    for (resource, amount) in hard.into_iter().flatten() {
        let used = text(quota, &["status", "used", resource]);
        let amount = amount.as_str().unwrap_or_default();
        cells[usize::from(resource.starts_with("limits."))]
            .push(format!("{resource}: {used}/{amount}"));
    }
    cells.map(|cells| cells.join(", "))
}

fn slice_cells(slice: &Value, age: String) -> Value {
    let ports = items(at(slice, &["ports"])).iter();
    let ports: Vec<_> = ports.map(|port| port["port"].to_string()).collect();
    let addresses: Vec<_> = items(at(slice, &["endpoints"]))
        .iter()
        .flat_map(|endpoint| items(at(endpoint, &["addresses"])))
        .filter_map(|address| address.as_str().map(str::to_owned))
        .collect();
    let ports = if ports.is_empty() {
        "<unset>".to_owned()
    } else {
        shorten(&ports)
    };
    let addresses = if addresses.is_empty() {
        "<unset>".to_owned()
    } else {
        shorten(&addresses)
    };
    json!([name(slice), slice["addressType"], ports, addresses, age])
}

fn daemon_set_cells(set: &Value, age: String) -> Value {
    let status = |key: &str| at(set, &["status", key]).as_i64().unwrap_or(0);
    let selector = at(set, &["spec", "template", "spec", "nodeSelector"]);
    let selector = format_selector(&json!({"matchLabels": selector}));
    let [names, images] = containers(set);
    json!([
        name(set),
        status("desiredNumberScheduled"),
        status("currentNumberScheduled"),
        status("numberReady"),
        status("updatedNumberScheduled"),
        status("numberAvailable"),
        or_none(&selector),
        age,
        names,
        images,
        format_selector(at(set, &["spec", "selector"])),
    ])
}

fn revision_cells(revision: &Value, age: String) -> Value {
    let owner = items(at(revision, &["metadata", "ownerReferences"]))
        .iter()
        .find(|owner| owner["controller"] == true)
        .map(|owner| {
            // Such as `statefulset.apps/web`.
            let group = text(owner, &["apiVersion"]).split('/').next();
            let kind = text(owner, &["kind"]).to_lowercase();
            format!("{kind}.{}/{}", group.unwrap_or(""), text(owner, &["name"]))
        });
    json!([
        name(revision),
        or_none(owner.as_deref().unwrap_or("")),
        revision["revision"],
        age
    ])
}

fn job_cells(job: &Value, age: String, now: OffsetDateTime) -> Value {
    let condition = |kind: &str| {
        items(at(job, &["status", "conditions"]))
            .iter()
            .find(|condition| condition["type"] == kind && condition["status"] == "True")
    };
    let is_true = |kind: &&str| condition(kind).is_some();
    let status = if let Some(end) = ["Complete", "Failed"].into_iter().find(is_true) {
        end
    } else if is_deleting(job) {
        "Terminating"
    } else {
        let mut others = ["Suspended", "FailureTarget", "SuccessCriteriaMet"].into_iter();
        others.find(is_true).unwrap_or("Running")
    };
    let number = |path: &[&str]| at(job, path).as_i64();
    let succeeded = number(&["status", "succeeded"]).unwrap_or(0);
    let completions = match number(&["spec", "completions"]) {
        Some(wanted) => format!("{succeeded}/{wanted}"),
        None => match number(&["spec", "parallelism"]) {
            Some(parallelism) if parallelism > 1 => format!("{succeeded}/1 of {parallelism}"),
            _ => format!("{succeeded}/1"),
        },
    };
    let failed_at = condition("Failed").map(|end| text(end, &["lastTransitionTime"]));
    let end = failed_at.unwrap_or(text(job, &["status", "completionTime"]));
    let start = parse_timestamp(text(job, &["status", "startTime"]));
    let duration = start.map(|start| {
        let end = parse_timestamp(end).unwrap_or(now);
        short_duration((end - start).whole_seconds().max(0))
    });
    let [names, images] = containers(job);
    json!([
        name(job),
        status,
        completions,
        duration.unwrap_or_default(),
        age,
        names,
        images,
        format_selector(at(job, &["spec", "selector"])),
    ])
}

fn cron_job_cells(cron_job: &Value, created: String, now: OffsetDateTime) -> Value {
    let [names, images] = containers(cron_job);
    let last = match text(cron_job, &["status", "lastScheduleTime"]) {
        "" => "<none>".to_owned(),
        time => age(time, now),
    };
    json!([
        name(cron_job),
        text(cron_job, &["spec", "schedule"]),
        or_none(text(cron_job, &["spec", "timeZone"])),
        at(cron_job, &["spec", "suspend"]) == true,
        items(at(cron_job, &["status", "active"])).len(),
        last,
        created,
        names,
        images,
        "<none>",
    ])
}

fn age(timestamp: &str, now: OffsetDateTime) -> String {
    parse_timestamp(timestamp).map_or_else(
        || "<unknown>".to_owned(),
        |created| short_duration((now - created).whole_seconds().max(0)),
    )
}

/// Format a duration like kubectl: precise when short, rounded down when long.
pub(crate) fn short_duration(seconds: i64) -> String {
    let (minutes, hours, days) = (seconds / 60, seconds / 3600, seconds / 86400);
    let with_rest = |value: i64, unit: &str, rest: i64, rest_unit: &str| match rest {
        0 => format!("{value}{unit}"),
        rest => format!("{value}{unit}{rest}{rest_unit}"),
    };
    match seconds {
        0..120 => format!("{seconds}s"),
        120..600 => with_rest(minutes, "m", seconds % 60, "s"),
        600..10_800 => format!("{minutes}m"),
        10_800..28_800 => with_rest(hours, "h", minutes % 60, "m"),
        28_800..172_800 => format!("{hours}h"),
        172_800..691_200 => with_rest(days, "d", hours % 24, "h"),
        _ if days < 730 => format!("{days}d"),
        _ if days < 2920 => with_rest(days / 365, "y", days % 365, "d"),
        _ => format!("{}y", days / 365),
    }
}

#[cfg(test)]
mod tests {
    use super::short_duration;

    #[test]
    fn durations_are_short() {
        for (seconds, text) in [
            (0, "0s"),
            (119, "119s"),
            (120, "2m"),
            (125, "2m5s"),
            (600, "10m"),
            (10_860, "3h1m"),
            (86_400, "24h"),
            (180_000, "2d2h"),
            (864_000, "10d"),
        ] {
            assert_eq!(short_duration(seconds), text);
        }
    }
}
