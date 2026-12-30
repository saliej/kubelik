//! Lists the Pods behind each Service, as EndpointSlices and as Endpoints.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::pods::is_finished;
use super::revisions::short_hash;
use super::{Pass, controller_uid, is_ready, namespace, owner_reference, scope_of, uid};
use crate::api::document::{at, is_deleting, items, name, text};
use crate::api::{
    ApiError, DeleteOptions, ENDPOINT_SLICES, ENDPOINTS, FieldValidation, PODS, Part, Resource,
    SERVICES, matches_labels,
};

const SERVICE_LABEL: &str = "kubernetes.io/service-name";
const HEADLESS_LABEL: &str = "service.kubernetes.io/headless";
const MANAGED_LABEL: &str = "endpointslice.kubernetes.io/managed-by";
const MANAGER: &str = "endpointslice-controller.k8s.io";
/// The manager of slices that repeat Endpoints which users wrote.
const MIRROR: &str = "endpointslicemirroring-controller.k8s.io";
const SKIP_MIRROR_LABEL: &str = "endpointslice.kubernetes.io/skip-mirror";
const ENDPOINTS_MANAGED_LABEL: &str = "endpoints.kubernetes.io/managed-by";
const ENDPOINTS_MANAGER: &str = "endpoint-controller";
const MAX_ENDPOINTS: usize = 100;

/// Endpoints by their ports. Pods can use different numbers for a port with the same name.
type Groups = BTreeMap<String, (Value, Vec<Value>)>;

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    let services = pass.list(&SERVICES)?;
    if services.is_empty() {
        return Ok(());
    }
    let pods = pass.list(&PODS)?;
    let slices = pass.list(&ENDPOINT_SLICES)?;
    let endpoints = pass.list(&ENDPOINTS)?;
    for service in services.iter().filter(|service| !is_deleting(service)) {
        let is_same =
            |other: &&Value| namespace(other) == namespace(service) && name(other) == name(service);
        let endpoints = endpoints.iter().find(is_same);
        let result = reconcile_one(pass, service, &pods, &slices, endpoints);
        pass.check(service, result);
    }
    Ok(())
}

fn reconcile_one(
    pass: &Pass,
    service: &Value,
    pods: &[Value],
    slices: &[Value],
    endpoints: Option<&Value>,
) -> Result<(), ApiError> {
    let spec = at(service, &["spec"]);
    if spec["type"] == "ExternalName" {
        write_slices(pass, service, MANAGER, &Groups::new(), slices)?;
        return write_slices(pass, service, MIRROR, &Groups::new(), slices);
    }
    let selector = at(spec, &["selector"]);
    if selector.as_object().is_none_or(|labels| labels.is_empty()) {
        // Somebody else says where the Service leads.
        let is_mirrored = |endpoints: &&Value| {
            let label = |key: &str| text(endpoints, &["metadata", "labels", key]);
            label(SKIP_MIRROR_LABEL) != "true"
                && label(ENDPOINTS_MANAGED_LABEL) != ENDPOINTS_MANAGER
                && !is_deleting(endpoints)
        };
        let groups = endpoints.filter(is_mirrored).map(mirror);
        return write_slices(pass, service, MIRROR, &groups.unwrap_or_default(), slices);
    }

    let selector = json!({"matchLabels": selector});
    let mut groups = Groups::new();
    let selected = pods.iter().filter(|pod| {
        namespace(pod) == namespace(service)
            && !is_finished(pod)
            && !text(pod, &["status", "podIP"]).is_empty()
            && matches_labels(&selector, at(pod, &["metadata", "labels"])).unwrap_or(false)
    });
    for pod in selected {
        let ports = ports(service, pod);
        let group = groups.entry(ports.to_string());
        let (_, list) = group.or_insert_with(|| (ports, Vec::new()));
        list.push(endpoint(service, pod));
    }
    write_endpoints(pass, service, &groups, endpoints)?;
    if groups.is_empty() {
        // Shows that the Service was looked at, and nothing was found.
        groups.insert(String::new(), (json!([]), Vec::new()));
    }
    write_slices(pass, service, MIRROR, &Groups::new(), slices)?;
    write_slices(pass, service, MANAGER, &groups, slices)
}

/// The ports of a Service with the numbers that a Pod uses.
fn ports(service: &Value, pod: &Value) -> Value {
    let ports = items(at(service, &["spec", "ports"])).iter();
    let ports = ports.filter_map(|port| {
        let target = &port["targetPort"];
        let number = match target.as_str() {
            Some(name) => named_port(pod, name, text(port, &["protocol"]))?,
            None => target.clone(),
        };
        let mut resolved = json!({
            // The name is empty if the only port has none.
            "name": text(port, &["name"]),
            "port": number,
            "protocol": port["protocol"],
        });
        if let Some(protocol) = port.get("appProtocol") {
            resolved["appProtocol"] = protocol.clone();
        }
        Some(resolved)
    });
    ports.collect()
}

fn named_port(pod: &Value, name: &str, protocol: &str) -> Option<Value> {
    let sidecars = items(at(pod, &["spec", "initContainers"])).iter();
    let sidecars = sidecars.filter(|container| container["restartPolicy"] == "Always");
    items(at(pod, &["spec", "containers"]))
        .iter()
        .chain(sidecars)
        .flat_map(|container| items(&container["ports"]))
        .find(|port| port["name"] == name && port["protocol"] == protocol)
        .map(|port| port["containerPort"].clone())
}

fn endpoint(service: &Value, pod: &Value) -> Value {
    let publishes_all = at(service, &["spec", "publishNotReadyAddresses"]) == true;
    let is_serving = is_ready(pod);
    let is_terminating = is_deleting(pod);
    let mut endpoint = json!({
        "addresses": [pod["status"]["podIP"]],
        "conditions": {
            "ready": publishes_all || is_serving && !is_terminating,
            "serving": publishes_all || is_serving,
            "terminating": is_terminating,
        },
        "nodeName": pod["spec"]["nodeName"],
        "targetRef": {
            "kind": "Pod",
            "namespace": pod["metadata"]["namespace"],
            "name": pod["metadata"]["name"],
            "uid": pod["metadata"]["uid"],
        },
    });
    // These Pods get their own host names.
    let hostname = text(pod, &["spec", "hostname"]);
    if !hostname.is_empty() && text(pod, &["spec", "subdomain"]) == name(service) {
        endpoint["hostname"] = hostname.into();
    }
    endpoint
}

/// Convert Endpoints to the form that slices have.
fn mirror(endpoints: &Value) -> Groups {
    let mut groups = Groups::new();
    for subset in items(at(endpoints, &["subsets"])) {
        let mut ports = items(at(subset, &["ports"])).to_vec();
        for port in &mut ports {
            if port["name"].is_null() {
                port["name"] = "".into();
            }
            if port["protocol"].is_null() {
                port["protocol"] = "TCP".into();
            }
        }
        let ports = Value::from(ports);
        let group = groups.entry(ports.to_string());
        let (_, list) = group.or_insert_with(|| (ports, Vec::new()));
        for (key, is_ready) in [("addresses", true), ("notReadyAddresses", false)] {
            for address in items(at(subset, &[key])) {
                // Slices contain one address family, and kubelik only supports this one.
                if text(address, &["ip"]).contains(':') {
                    continue;
                }
                let mut endpoint = json!({
                    "addresses": [address["ip"]],
                    "conditions": {"ready": is_ready},
                });
                for key in ["hostname", "nodeName", "targetRef"] {
                    if !at(address, &[key]).is_null() {
                        endpoint[key] = address[key].clone();
                    }
                }
                list.push(endpoint);
            }
        }
    }
    groups
}

/// Make the slices of a manager contain exactly these endpoints.
fn write_slices(
    pass: &Pass,
    service: &Value,
    manager: &str,
    groups: &Groups,
    slices: &[Value],
) -> Result<(), ApiError> {
    let mut old: BTreeMap<_, _> = slices
        .iter()
        .filter(|slice| {
            controller_uid(slice) == Some(uid(service))
                && text(slice, &["metadata", "labels", MANAGED_LABEL]) == manager
                && !is_deleting(slice)
        })
        .map(|slice| (name(slice).to_owned(), slice))
        .collect();
    let mut labels = at(service, &["metadata", "labels"]).clone();
    if labels.is_null() {
        labels = json!({});
    }
    labels[SERVICE_LABEL] = name(service).into();
    labels[MANAGED_LABEL] = manager.into();
    if at(service, &["spec", "clusterIP"]) == "None" {
        labels[HEADLESS_LABEL] = "".into();
    }
    for (key, (ports, endpoints)) in groups {
        let base = format!(
            "{}-{}",
            name(service),
            short_hash(&format!("{manager}{key}"))
        );
        let mut chunks: Vec<_> = endpoints.chunks(MAX_ENDPOINTS).collect();
        if chunks.is_empty() {
            chunks.push(&[]);
        }
        for (index, endpoints) in chunks.into_iter().enumerate() {
            let slice_name = match index {
                0 => base.clone(),
                index => format!("{base}-{index}"),
            };
            let slice = json!({
                "metadata": {
                    "name": slice_name,
                    "labels": labels,
                    "ownerReferences": [owner_reference(service)],
                },
                "addressType": "IPv4",
                "ports": ports,
                "endpoints": endpoints,
            });
            let old = old.remove(&slice_name);
            write(pass, &ENDPOINT_SLICES, service, old, slice)?;
        }
    }
    for slice in old.into_values() {
        delete(pass, &ENDPOINT_SLICES, slice)?;
    }
    Ok(())
}

/// Write the older form of the same information, which some programs still read.
fn write_endpoints(
    pass: &Pass,
    service: &Value,
    groups: &Groups,
    old: Option<&Value>,
) -> Result<(), ApiError> {
    let mut subsets = Vec::new();
    for (ports, endpoints) in groups.values() {
        let mut lists = [Vec::new(), Vec::new()];
        let present = endpoints.iter().filter(|endpoint| {
            endpoint["conditions"]["terminating"] != true || endpoint["conditions"]["ready"] == true
        });
        for endpoint in present {
            let mut address = json!({"ip": endpoint["addresses"][0]});
            for key in ["hostname", "nodeName", "targetRef"] {
                if !at(endpoint, &[key]).is_null() {
                    address[key] = endpoint[key].clone();
                }
            }
            let is_ready = endpoint["conditions"]["ready"] == true;
            lists[usize::from(!is_ready)].push(address);
        }
        let mut subset = json!({});
        for (key, list) in ["addresses", "notReadyAddresses"].into_iter().zip(lists) {
            if !list.is_empty() {
                subset[key] = list.into();
            }
        }
        if subset != json!({}) {
            let mut ports = ports.clone();
            for port in ports.as_array_mut().into_iter().flatten() {
                if port["name"] == ""
                    && let Some(fields) = port.as_object_mut()
                {
                    fields.remove("name");
                }
            }
            if ports != json!([]) {
                subset["ports"] = ports;
            }
            subsets.push(subset);
        }
    }
    let mut labels = at(service, &["metadata", "labels"]).clone();
    if labels.is_null() {
        labels = json!({});
    }
    labels[ENDPOINTS_MANAGED_LABEL] = ENDPOINTS_MANAGER.into();
    if at(service, &["spec", "clusterIP"]) == "None" {
        labels[HEADLESS_LABEL] = "".into();
    }
    let endpoints = json!({
        "metadata": {
            "name": name(service),
            "labels": labels,
            "ownerReferences": [owner_reference(service)],
        },
        "subsets": subsets,
    });
    write(pass, &ENDPOINTS, service, old, endpoints)
}

/// Create an object, or change the existing one if it differs.
fn write(
    pass: &Pass,
    resource: &'static Resource,
    service: &Value,
    old: Option<&Value>,
    mut new: Value,
) -> Result<(), ApiError> {
    let Some(old) = old else {
        let scope = scope_of(resource, service);
        return pass
            .registry
            .create(&scope, new, FieldValidation::Ignore)
            .map(|_| ());
    };
    // A merge patch only removes what is null.
    let labels = at(old, &["metadata", "labels"]).as_object();
    for key in labels.into_iter().flat_map(|labels| labels.keys()) {
        if at(&new, &["metadata", "labels", key]).is_null() {
            new["metadata"]["labels"][key] = Value::Null;
        }
    }
    pass.patch(resource, old, Part::Main, new).map(|_| ())
}

fn delete(pass: &Pass, resource: &'static Resource, object: &Value) -> Result<(), ApiError> {
    let options = DeleteOptions {
        uid: Some(uid(object).to_owned()),
        ..DeleteOptions::default()
    };
    let scope = scope_of(resource, object);
    pass.registry.delete(&scope, name(object), &options)?;
    Ok(())
}
