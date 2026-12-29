//! Ingresses, their classes, and the addresses of Services.

use std::net::IpAddr;

use serde_json::{Value, json};

use super::document::{at, is_deleting, items, name, parse_timestamp, text};
use super::error::Cause;
use super::service::{NETWORK, NETWORK_PREFIX};
use super::validation::{SUBDOMAIN_RULE, is_dns_label, is_dns_subdomain, one_of};

pub(super) const GROUP: &str = "networking.k8s.io";
/// Both existed before the field `ingressClassName`, and some programs still use them.
pub(super) const CLASS_ANNOTATION: &str = "kubernetes.io/ingress.class";
pub(super) const DEFAULT_ANNOTATION: &str = "ingressclass.kubernetes.io/is-default-class";
/// The only object with the network of Services.
const SERVICE_NETWORK: &str = "kubernetes";

const PATH_TYPES: [&str; 3] = ["Exact", "ImplementationSpecific", "Prefix"];
const INVALID_SEQUENCES: [&str; 5] = ["//", "/./", "/../", "%2f", "%2F"];
const INVALID_SUFFIXES: [&str; 2] = ["/..", "/."];

pub(super) fn validate_ingress(ingress: &Value, causes: &mut Vec<Cause>) {
    let spec = at(ingress, &["spec"]);
    let rules = items(at(spec, &["rules"]));
    let backend = at(spec, &["defaultBackend"]);
    if backend.is_null() && rules.is_empty() {
        let detail = "either `defaultBackend` or `rules` must be specified";
        causes.push(Cause::invalid("spec", &json!([]), detail));
    }
    if !backend.is_null() {
        validate_backend(backend, "spec.defaultBackend", causes);
    }
    for (index, rule) in rules.iter().enumerate() {
        let field = format!("spec.rules[{index}]");
        if !text(rule, &["host"]).is_empty() {
            validate_host(&rule["host"], &format!("{field}.host"), causes);
        }
        let http = at(rule, &["http"]);
        if http.is_null() {
            continue;
        }
        let paths = items(at(http, &["paths"]));
        if paths.is_empty() {
            causes.push(Cause::required(format!("{field}.http.paths"), ""));
        }
        for (index, path) in paths.iter().enumerate() {
            validate_path(path, &format!("{field}.http.paths[{index}]"), causes);
        }
    }
    for (index, tls) in items(at(spec, &["tls"])).iter().enumerate() {
        let field = format!("spec.tls[{index}]");
        for (index, host) in items(at(tls, &["hosts"])).iter().enumerate() {
            validate_host(host, &format!("{field}.hosts[{index}]"), causes);
        }
        let secret = text(tls, &["secretName"]);
        if !secret.is_empty() && !is_dns_subdomain(secret) {
            let field = format!("{field}.secretName");
            causes.push(Cause::invalid(field, &tls["secretName"], SUBDOMAIN_RULE));
        }
    }
    let class = at(spec, &["ingressClassName"]);
    if class.as_str().is_some_and(|class| !is_dns_subdomain(class)) {
        let field = "spec.ingressClassName";
        causes.push(Cause::invalid(field, class, SUBDOMAIN_RULE));
    }
}

/// Check what is only a rule for new Ingresses.
pub(super) fn validate_new_ingress(ingress: &Value, causes: &mut Vec<Cause>) {
    let class = at(ingress, &["spec", "ingressClassName"]);
    let annotation = at(ingress, &["metadata", "annotations", CLASS_ANNOTATION]);
    if !class.is_null() && !annotation.is_null() && class != annotation {
        let field = format!("annotations.{CLASS_ANNOTATION}");
        let detail = "must match `ingressClassName` when both are specified";
        causes.push(Cause::invalid(field, annotation, detail));
    }
}

/// Check a host name, whose first part can be a wildcard.
fn validate_host(host: &Value, field: &str, causes: &mut Vec<Cause>) {
    let name = host.as_str().unwrap_or_default();
    let detail = if name.parse::<IpAddr>().is_ok() {
        "must be a DNS name, not an IP address"
    } else if !is_dns_subdomain(name.strip_prefix("*.").unwrap_or(name)) {
        SUBDOMAIN_RULE
    } else {
        return;
    };
    causes.push(Cause::invalid(field, host, detail));
}

fn validate_path(entry: &Value, field: &str, causes: &mut Vec<Cause>) {
    let kind = at(entry, &["pathType"]);
    if kind.is_null() {
        let detail = "pathType must be specified";
        causes.push(Cause::required(format!("{field}.pathType"), detail));
        return;
    }
    one_of(
        entry,
        &["pathType"],
        &format!("{field}.pathType"),
        &PATH_TYPES,
        causes,
    );
    let path = text(entry, &["path"]);
    let is_free = kind == "ImplementationSpecific";
    let mut refuse = |detail: String| {
        causes.push(Cause::invalid(
            format!("{field}.path"),
            &json!(path),
            &detail,
        ));
    };
    if !path.starts_with('/') && !(is_free && path.is_empty()) {
        refuse("must be an absolute path".to_owned());
    }
    if !is_free {
        for sequence in INVALID_SEQUENCES {
            if path.contains(sequence) {
                refuse(format!("must not contain '{sequence}'"));
            }
        }
        for suffix in INVALID_SUFFIXES {
            if path.ends_with(suffix) {
                refuse(format!("cannot end with '{suffix}'"));
            }
        }
    }
    let backend = at(entry, &["backend"]);
    validate_backend(backend, &format!("{field}.backend"), causes);
}

fn validate_backend(backend: &Value, field: &str, causes: &mut Vec<Cause>) {
    let service = at(backend, &["service"]);
    let resource = at(backend, &["resource"]);
    let empty = json!("");
    if service.is_null() == resource.is_null() {
        let detail = if service.is_null() {
            "resource or service backend is required"
        } else {
            "cannot set both resource and service backends"
        };
        causes.push(Cause::invalid(field, &empty, detail));
        return;
    }
    if service.is_null() {
        validate_reference(resource, &format!("{field}.resource"), causes);
        return;
    }
    let service_name = text(service, &["name"]);
    if service_name.is_empty() {
        causes.push(Cause::required(format!("{field}.service.name"), ""));
    } else if !is_dns_label(service_name) {
        let detail = "must be a DNS label";
        let field = format!("{field}.service.name");
        causes.push(Cause::invalid(field, &service["name"], detail));
    }
    let port_name = text(service, &["port", "name"]);
    let number = at(service, &["port", "number"]).as_i64().unwrap_or(0);
    match (port_name.is_empty(), number) {
        (true, 0) => {
            causes.push(Cause::required(field, "port name or number is required"));
        }
        (true, number) if !(1..=65535).contains(&number) => {
            let field = format!("{field}.service.port.number");
            let detail = "must be between 1 and 65535, inclusive";
            causes.push(Cause::invalid(field, &json!(number), detail));
        }
        (false, 0) if !is_port_name(port_name) => {
            let field = format!("{field}.service.port.name");
            let detail = "must have at most 15 lower case letters, digits, and '-', with at \
                          least one letter";
            causes.push(Cause::invalid(field, &json!(port_name), detail));
        }
        (false, number) if number != 0 => {
            let detail = "cannot set both port name & port number";
            causes.push(Cause::invalid(field, &empty, detail));
        }
        _ => {}
    }
}

fn is_port_name(name: &str) -> bool {
    name.len() <= 15
        && is_dns_label(name)
        && !name.contains("--")
        && name.contains(|letter: char| letter.is_ascii_lowercase())
}

/// Check a reference to an object of any type.
fn validate_reference(reference: &Value, field: &str, causes: &mut Vec<Cause>) {
    let group = at(reference, &["apiGroup"]);
    if group.as_str().is_some_and(|group| !is_dns_subdomain(group)) {
        let field = format!("{field}.apiGroup");
        causes.push(Cause::invalid(field, group, SUBDOMAIN_RULE));
    }
    for key in ["kind", "name"] {
        let value = text(reference, &[key]);
        let field = format!("{field}.{key}");
        if value.is_empty() {
            causes.push(Cause::required(field, ""));
        } else if value.contains(['/', '%']) || [".", ".."].contains(&value) {
            let detail = "must be a segment of a path, without '/' and '%'";
            causes.push(Cause::invalid(field, &reference[key], detail));
        }
    }
}

pub(super) fn validate_class(class: &Value, causes: &mut Vec<Cause>) {
    let controller = text(class, &["spec", "controller"]);
    let field = "spec.controller";
    let is_valid = controller.split_once('/').is_some_and(|(domain, path)| {
        let is_allowed =
            |letter: char| letter.is_ascii_alphanumeric() || "/-._~%!$&'()*+,;=:".contains(letter);
        is_dns_subdomain(domain) && !path.is_empty() && path.chars().all(is_allowed)
    });
    if controller.is_empty() {
        causes.push(Cause::required(field, ""));
    } else if !is_valid || controller.len() > 250 {
        let detail = "must be a domain and a path, for example acme.io/foo, with at most 250 \
                      characters";
        causes.push(Cause::invalid(field, &json!(controller), detail));
    }

    let parameters = at(class, &["spec", "parameters"]);
    if parameters.is_null() {
        return;
    }
    let field = "spec.parameters";
    validate_reference(parameters, field, causes);
    let scopes = ["Cluster", "Namespace"];
    let namespace = at(parameters, &["namespace"]);
    one_of(
        parameters,
        &["scope"],
        &format!("{field}.scope"),
        &scopes,
        causes,
    );
    let field = format!("{field}.namespace");
    match text(parameters, &["scope"]) {
        "Namespace" if namespace.is_null() => {
            let detail = "`parameters.scope` is set to 'Namespace'";
            causes.push(Cause::required(field, detail));
        }
        "Namespace" if !namespace.as_str().is_some_and(is_dns_label) => {
            causes.push(Cause::invalid(field, namespace, "must be a DNS label"));
        }
        "Cluster" if !namespace.is_null() => {
            causes.push(Cause::forbidden(
                &field,
                "`parameters.scope` is set to 'Cluster'",
            ));
        }
        _ => {}
    }
}

pub(super) fn set_class_defaults(class: &mut Value) {
    if let Some(parameters) = class["spec"].get_mut("parameters")
        && parameters.is_object()
    {
        super::document::set_default(parameters, "scope", "Cluster");
    }
}

pub(super) fn validate_class_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let controller = |class| at(class, &["spec", "controller"]);
    if controller(new) != controller(old) {
        let detail = "field is immutable";
        causes.push(Cause::invalid("spec.controller", controller(new), detail));
    }
}

pub(super) fn is_default_class(class: &Value) -> bool {
    text(class, &["metadata", "annotations", DEFAULT_ANNOTATION]) == "true"
}

/// Give a new Ingress without a class the default one. If there are several, the newest one wins.
pub(super) fn apply_class(ingress: &mut Value, classes: &[Value]) {
    let has_class = !at(ingress, &["spec", "ingressClassName"]).is_null()
        || !at(ingress, &["metadata", "annotations", CLASS_ANNOTATION]).is_null();
    if has_class || !at(ingress, &["spec"]).is_object() {
        return;
    }
    let created = |class: &&Value| {
        let time = parse_timestamp(text(class, &["metadata", "creationTimestamp"]));
        (time, std::cmp::Reverse(name(class).to_owned()))
    };
    let defaults = classes
        .iter()
        .filter(|class| is_default_class(class) && !is_deleting(class));
    if let Some(class) = defaults.max_by_key(created) {
        ingress["spec"]["ingressClassName"] = name(class).into();
    }
}

/// The network of Services, which cannot be changed yet.
pub(super) fn service_network() -> Value {
    let network = format!("{}/{NETWORK_PREFIX}", std::net::Ipv4Addr::from(NETWORK));
    json!({"metadata": {"name": SERVICE_NETWORK}, "spec": {"cidrs": [network]}})
}

pub(super) fn prepare_service_network(network: &mut Value) {
    network["status"] = json!({"conditions": [{
        "type": "Ready",
        "status": "True",
        "reason": "",
        "message": "Kubernetes Service CIDR is ready",
        "lastTransitionTime": super::document::now_timestamp(),
    }]});
}

pub(super) fn validate_service_network(network: &Value, causes: &mut Vec<Cause>) {
    let expected = service_network();
    if name(network) != SERVICE_NETWORK || network["spec"] != expected["spec"] {
        let detail = "Konex does not support other networks for Services";
        causes.push(Cause::forbidden("spec.cidrs", detail));
    }
}

/// Check an object that reserves an address, whose name is this address.
pub(super) fn validate_address(object: &Value, causes: &mut Vec<Cause>) {
    let address = name(object);
    let parsed = address.parse::<IpAddr>().ok();
    if parsed.is_none_or(|parsed| parsed.to_string() != address) {
        let detail = "must be an IP address in its usual form";
        let value = &object["metadata"]["name"];
        causes.push(Cause::invalid("metadata.name", value, detail));
    }
    let parent = at(object, &["spec", "parentRef"]);
    if parent.is_null() {
        causes.push(Cause::required("spec.parentRef", ""));
        return;
    }
    for key in ["resource", "name"] {
        if text(parent, &[key]).is_empty() {
            causes.push(Cause::required(format!("spec.parentRef.{key}"), ""));
        }
    }
}

pub(super) fn validate_address_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    if new["spec"] != old["spec"] {
        let field = "spec.parentRef";
        causes.push(Cause::invalid(
            field,
            at(new, &["spec", "parentRef"]),
            "field is immutable",
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(validate: fn(&Value, &mut Vec<Cause>), object: &Value) -> Vec<String> {
        let mut causes = Vec::new();
        validate(object, &mut causes);
        causes.into_iter().map(|cause| cause.field).collect()
    }

    #[test]
    fn ingresses_are_checked() {
        let ingress = |rule: Value| json!({"spec": {"rules": [rule]}});
        let path = |kind: &str, path: &str, port: Value| {
            let service = json!({"name": "web", "port": port});
            let path = json!({"pathType": kind, "path": path, "backend": {"service": service}});
            json!({"host": "*.example.com", "http": {"paths": [path]}})
        };
        let check = |rule| fields(validate_ingress, &ingress(rule));
        let good = json!({"number": 80});
        assert!(check(path("Prefix", "/", good.clone())).is_empty());
        assert!(check(path("ImplementationSpecific", "", json!({"name": "http"}))).is_empty());
        let entry = "spec.rules[0].http.paths[0]";
        for (rule, field) in [
            (path("Prefix", "a", good.clone()), ".path"),
            (path("Exact", "/a//b", good.clone()), ".path"),
            (path("Exact", "/a/..", good.clone()), ".path"),
            (path("Regex", "/a", good.clone()), ".pathType"),
            (path("Exact", "/a", json!({})), ".backend"),
            (
                path("Exact", "/a", json!({"number": 80, "name": "a"})),
                ".backend",
            ),
            (
                path("Exact", "/a", json!({"number": 70000})),
                ".backend.service.port.number",
            ),
        ] {
            assert_eq!(check(rule), [format!("{entry}{field}")]);
        }
        assert_eq!(check(json!({"host": "10.0.0.1"})), ["spec.rules[0].host"]);
        assert_eq!(check(json!({"host": "a.*.com"})), ["spec.rules[0].host"]);
        assert_eq!(check(json!({"http": {}})), ["spec.rules[0].http.paths"]);
        assert_eq!(fields(validate_ingress, &json!({"spec": {}})), ["spec"]);
    }

    #[test]
    fn classes_are_checked() {
        let class = |spec: Value| fields(validate_class, &json!({"spec": spec}));
        assert!(class(json!({"controller": "example.com/ingress"})).is_empty());
        assert_eq!(class(json!({"controller": "ingress"})), ["spec.controller"]);
        let parameters = json!({"kind": "A", "name": "b", "scope": "Namespace"});
        let spec = json!({"controller": "example.com/a", "parameters": parameters});
        assert_eq!(class(spec), ["spec.parameters.namespace"]);
    }

    #[test]
    fn the_newest_default_class_is_used() {
        let class = |name: &str, time: &str, is_default: &str| {
            json!({"metadata": {
                "name": name,
                "creationTimestamp": time,
                "annotations": {DEFAULT_ANNOTATION: is_default},
            }})
        };
        let classes = [
            class("old", "2026-01-01T00:00:00Z", "true"),
            class("new", "2026-01-02T00:00:00Z", "true"),
            class("other", "2026-01-03T00:00:00Z", "false"),
        ];
        let mut ingress = json!({"spec": {}});
        apply_class(&mut ingress, &classes);
        assert_eq!(ingress["spec"]["ingressClassName"], "new");
        let mut ingress = json!({
            "metadata": {"annotations": {CLASS_ANNOTATION: "nginx"}},
            "spec": {},
        });
        apply_class(&mut ingress, &classes);
        assert!(ingress["spec"].get("ingressClassName").is_none());
    }
}
