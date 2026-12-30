//! Devices that Pods can claim (`resource.k8s.io`). kubelik stores and checks these objects, but it
//! has no drivers, so it allocates nothing, and Pods that claim devices are not scheduled.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::conditions::compile_as;
use super::document::{at, items, set_default, text};
use super::error::Cause;
use super::validation::{is_dns_label, is_dns_subdomain, is_label_value, is_qualified_name};
use crate::cel::{Environment, Type, UNKNOWN};

pub(crate) const GROUP: &str = "resource.k8s.io";
const MAX_SELECTORS: usize = 32;
const MAX_REQUESTS: usize = 32;
const MAX_SUBREQUESTS: usize = 8;
const MAX_CONFIGS: usize = 32;
const MAX_DEVICES: usize = 128;
const MAX_RESERVATIONS: usize = 256;
const MAX_TOLERATIONS: usize = 16;
const ALLOCATION_MODES: [&str; 2] = ["ExactCount", "All"];
const TAINT_EFFECTS: [&str; 3] = ["None", "NoSchedule", "NoExecute"];
const TOLERATION_EFFECTS: [&str; 2] = ["NoSchedule", "NoExecute"];
const OPERATORS: [&str; 2] = ["Exists", "Equal"];

// Defaults, as in upstream.

pub(super) fn set_class_defaults(_class: &mut Value) {}

pub(super) fn set_claim_defaults(claim: &mut Value) {
    if let Some(spec) = claim.get_mut("spec") {
        set_claim_spec_defaults(spec);
    }
}

pub(super) fn set_template_defaults(template: &mut Value) {
    if let Some(spec) = template.pointer_mut("/spec/spec") {
        set_claim_spec_defaults(spec);
    }
}

fn set_claim_spec_defaults(spec: &mut Value) {
    let Some(Value::Array(requests)) = spec.pointer_mut("/devices/requests") else {
        return;
    };
    for request in requests {
        if let Some(exactly) = request.get_mut("exactly") {
            set_request_defaults(exactly);
        }
        if let Some(Value::Array(subrequests)) = request.get_mut("firstAvailable") {
            subrequests.iter_mut().for_each(set_request_defaults);
        }
    }
}

fn set_request_defaults(request: &mut Value) {
    set_default(request, "allocationMode", json!("ExactCount"));
    if request["allocationMode"] == "ExactCount" && request["count"].as_i64().unwrap_or(0) == 0 {
        request["count"] = json!(1);
    }
    if let Some(Value::Array(tolerations)) = request.get_mut("tolerations") {
        for toleration in tolerations {
            set_default(toleration, "operator", json!("Equal"));
        }
    }
}

// Validation.

pub(super) fn validate_class(class: &Value, causes: &mut Vec<Cause>) {
    let spec = &class["spec"];
    selectors(&spec["selectors"], "spec.selectors", causes);
    configs(&spec["config"], "spec.config", false, causes);
    let resource = text(spec, &["extendedResourceName"]);
    if !resource.is_empty() && !is_qualified_name(resource) {
        let detail = "must be a resource name like example.com/gpu";
        causes.push(Cause::invalid(
            "spec.extendedResourceName",
            &resource.into(),
            detail,
        ));
    }
}

pub(super) fn validate_claim(claim: &Value, causes: &mut Vec<Cause>) {
    claim_spec(&claim["spec"], "spec", causes);
    let reserved = items(at(claim, &["status", "reservedFor"]));
    if reserved.len() > MAX_RESERVATIONS {
        causes.push(too_many(
            "status.reservedFor",
            reserved.len(),
            MAX_RESERVATIONS,
        ));
    }
    let mut uids = HashSet::new();
    for (index, consumer) in reserved.iter().enumerate() {
        let path = format!("status.reservedFor[{index}]");
        for field in ["resource", "name", "uid"] {
            if text(consumer, &[field]).is_empty() {
                causes.push(Cause::required(format!("{path}.{field}"), ""));
            }
        }
        let uid = text(consumer, &["uid"]);
        if !uid.is_empty() && !uids.insert(uid) {
            causes.push(Cause::duplicate(format!("{path}.uid"), uid));
        }
    }
}

/// The claim says what Pods need, so only its status can change.
pub(super) fn validate_claim_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    if new["spec"] != old["spec"] {
        causes.push(Cause::invalid("spec", &new["spec"], "field is immutable"));
    }
}

/// Devices stay allocated while consumers have them, as in upstream.
pub(super) fn validate_claim_status_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let allocation = at(new, &["status", "allocation"]);
    let old_allocation = at(old, &["status", "allocation"]);
    let reserved = !items(at(new, &["status", "reservedFor"])).is_empty();
    if reserved && allocation.is_null() {
        let detail = "may not be specified when `allocated` is not set";
        causes.push(Cause::forbidden("status.reservedFor", detail));
    }
    if !old_allocation.is_null() && !allocation.is_null() && allocation != old_allocation {
        causes.push(Cause::invalid(
            "status.allocation",
            allocation,
            "field is immutable",
        ));
    }
    if !old_allocation.is_null() && allocation.is_null() && reserved {
        let detail = "deallocation of a reserved resource is not allowed";
        causes.push(Cause::forbidden("status.allocation", detail));
    }
}

pub(super) fn validate_template(template: &Value, causes: &mut Vec<Cause>) {
    claim_spec(&template["spec"]["spec"], "spec.spec", causes);
}

pub(super) fn validate_template_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    if new["spec"] != old["spec"] {
        causes.push(Cause::invalid("spec", &new["spec"], "field is immutable"));
    }
}

pub(super) fn validate_slice(slice: &Value, causes: &mut Vec<Cause>) {
    let spec = &slice["spec"];
    let driver = text(spec, &["driver"]);
    if driver.is_empty() {
        causes.push(Cause::required("spec.driver", ""));
    } else if !is_dns_subdomain(driver) {
        let detail = "must be a DNS subdomain";
        causes.push(Cause::invalid("spec.driver", &driver.into(), detail));
    }
    let pool = &spec["pool"];
    let pool_name = text(pool, &["name"]);
    if pool_name.is_empty() {
        causes.push(Cause::required("spec.pool.name", ""));
    } else if !is_pool_name(pool_name) {
        let detail = "must be DNS subdomains separated by slashes";
        causes.push(Cause::invalid("spec.pool.name", &pool_name.into(), detail));
    }
    if pool["generation"]
        .as_i64()
        .is_some_and(|generation| generation < 0)
    {
        let detail = "must be greater than or equal to 0";
        causes.push(Cause::invalid(
            "spec.pool.generation",
            &pool["generation"],
            detail,
        ));
    }
    if !pool["resourceSliceCount"]
        .as_i64()
        .is_some_and(|count| count > 0)
    {
        let detail = "must be greater than 0";
        let count = &pool["resourceSliceCount"];
        causes.push(Cause::invalid(
            "spec.pool.resourceSliceCount",
            count,
            detail,
        ));
    }
    let places = [
        !text(spec, &["nodeName"]).is_empty(),
        !spec["nodeSelector"].is_null(),
        spec["allNodes"] == true,
        spec["perDeviceNodeSelection"] == true,
    ];
    if places.iter().filter(|is_set| **is_set).count() != 1 {
        let detail = "exactly one of nodeName, nodeSelector, allNodes, or perDeviceNodeSelection \
                      is required";
        causes.push(Cause::required("spec", detail));
    }
    let devices = items(&spec["devices"]);
    if devices.len() > MAX_DEVICES {
        causes.push(too_many("spec.devices", devices.len(), MAX_DEVICES));
    }
    let mut names = HashSet::new();
    for (index, device) in devices.iter().enumerate() {
        let path = format!("spec.devices[{index}]");
        label_name(device, &path, &mut names, causes);
        taints(&device["taints"], &format!("{path}.taints"), causes);
    }
}

/// The node of a slice stays, because drivers publish one set of slices per node.
pub(super) fn validate_slice_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    for field in ["nodeName", "driver"] {
        if new["spec"][field] != old["spec"][field] {
            let path = format!("spec.{field}");
            causes.push(Cause::invalid(
                path,
                &new["spec"][field],
                "field is immutable",
            ));
        }
    }
}

/// Status comes from controllers, so new claims and rules start with an empty one, as in upstream.
pub(super) fn drop_status(object: &mut Value) {
    if let Some(fields) = object.as_object_mut() {
        fields.insert("status".to_owned(), json!({}));
    }
}

/// Taints have the time when they were added, on every write, as in upstream.
pub(super) fn set_taint_rule_defaults(rule: &mut Value) {
    if let Some(taint) = rule.pointer_mut("/spec/taint") {
        set_taint_defaults(taint);
    }
}

pub(super) fn set_slice_defaults(slice: &mut Value) {
    let Some(Value::Array(devices)) = slice.pointer_mut("/spec/devices") else {
        return;
    };
    for device in devices {
        if let Some(Value::Array(taints)) = device.get_mut("taints") {
            taints.iter_mut().for_each(set_taint_defaults);
        }
    }
}

fn set_taint_defaults(taint: &mut Value) {
    if taint.is_object() {
        set_default(taint, "timeAdded", super::document::now_timestamp());
    }
}

/// Pool names are DNS subdomains, separated by slashes.
fn is_pool_name(name: &str) -> bool {
    name.len() <= 253 && name.split('/').all(is_dns_subdomain)
}

pub(super) fn validate_taint_rule(rule: &Value, causes: &mut Vec<Cause>) {
    taint(&rule["spec"]["taint"], "spec.taint", causes);
    let selector = &rule["spec"]["deviceSelector"];
    for field in ["driver", "pool", "device"] {
        let value = text(selector, &[field]);
        let is_valid = match field {
            "driver" => is_dns_subdomain(value),
            "pool" => is_pool_name(value),
            _ => is_dns_label(value),
        };
        if !value.is_empty() && !is_valid {
            let path = format!("spec.deviceSelector.{field}");
            causes.push(Cause::invalid(path, &value.into(), "must be a valid name"));
        }
    }
}

fn claim_spec(spec: &Value, path: &str, causes: &mut Vec<Cause>) {
    let devices = &spec["devices"];
    let requests = items(&devices["requests"]);
    let path = format!("{path}.devices");
    if requests.len() > MAX_REQUESTS {
        causes.push(too_many(
            &format!("{path}.requests"),
            requests.len(),
            MAX_REQUESTS,
        ));
    }
    let mut names = HashSet::new();
    for (index, request) in requests.iter().enumerate() {
        let at = format!("{path}.requests[{index}]");
        label_name(request, &at, &mut names, causes);
        let exactly = &request["exactly"];
        let first = items(&request["firstAvailable"]);
        match (exactly.is_null(), first.is_empty()) {
            (false, true) => exact_request(exactly, &format!("{at}.exactly"), causes),
            (true, false) => {
                if first.len() > MAX_SUBREQUESTS {
                    let field = format!("{at}.firstAvailable");
                    causes.push(too_many(&field, first.len(), MAX_SUBREQUESTS));
                }
                let mut names = HashSet::new();
                for (index, subrequest) in first.iter().enumerate() {
                    let at = format!("{at}.firstAvailable[{index}]");
                    label_name(subrequest, &at, &mut names, causes);
                    exact_request(subrequest, &at, causes);
                }
            }
            _ => {
                let detail = "exactly one of exactly or firstAvailable is required";
                causes.push(Cause::required(at, detail));
            }
        }
    }
    let known: HashSet<&str> = requests
        .iter()
        .map(|request| text(request, &["name"]))
        .collect();
    let refer = |list: &Value, field: &str, causes: &mut Vec<Cause>| {
        for (index, name) in items(list).iter().enumerate() {
            let name = name.as_str().unwrap_or_default();
            let parent = name.split('/').next().unwrap_or_default();
            if !known.contains(parent) {
                let detail = "must be the name of a request in the claim";
                causes.push(Cause::invalid(
                    format!("{field}[{index}]"),
                    &name.into(),
                    detail,
                ));
            }
        }
    };
    for (index, constraint) in items(&devices["constraints"]).iter().enumerate() {
        let at = format!("{path}.constraints[{index}]");
        refer(&constraint["requests"], &format!("{at}.requests"), causes);
        let attribute = text(constraint, &["matchAttribute"]);
        let distinct = text(constraint, &["distinctAttribute"]);
        if attribute.is_empty() == distinct.is_empty() {
            let detail = "exactly one of matchAttribute or distinctAttribute is required";
            causes.push(Cause::required(at, detail));
        }
    }
    configs(&devices["config"], &format!("{path}.config"), true, causes);
    for (index, config) in items(&devices["config"]).iter().enumerate() {
        let at = format!("{path}.config[{index}].requests");
        refer(&config["requests"], &at, causes);
    }
}

fn exact_request(request: &Value, path: &str, causes: &mut Vec<Cause>) {
    let class = text(request, &["deviceClassName"]);
    if class.is_empty() {
        causes.push(Cause::required(format!("{path}.deviceClassName"), ""));
    } else if !is_dns_subdomain(class) {
        let detail = "must be a DNS subdomain";
        causes.push(Cause::invalid(
            format!("{path}.deviceClassName"),
            &class.into(),
            detail,
        ));
    }
    selectors(&request["selectors"], &format!("{path}.selectors"), causes);
    let mode = text(request, &["allocationMode"]);
    if !mode.is_empty() && !ALLOCATION_MODES.contains(&mode) {
        let field = format!("{path}.allocationMode");
        causes.push(Cause::unsupported(field, mode, &ALLOCATION_MODES));
    }
    let count = &request["count"];
    match mode {
        "All" if !count.is_null() => {
            let detail = "must not be specified when allocationMode is All";
            causes.push(Cause::invalid(format!("{path}.count"), count, detail));
        }
        "ExactCount" | "" if count.as_i64().is_some_and(|count| count <= 0) => {
            let detail = "must be greater than zero";
            causes.push(Cause::invalid(format!("{path}.count"), count, detail));
        }
        _ => {}
    }
    let tolerations = items(&request["tolerations"]);
    if tolerations.len() > MAX_TOLERATIONS {
        let field = format!("{path}.tolerations");
        causes.push(too_many(&field, tolerations.len(), MAX_TOLERATIONS));
    }
    for (index, toleration) in tolerations.iter().enumerate() {
        let at = format!("{path}.tolerations[{index}]");
        let key = text(toleration, &["key"]);
        if !key.is_empty() && !is_qualified_name(key) {
            let detail = "must be a name like those of labels";
            causes.push(Cause::invalid(format!("{at}.key"), &key.into(), detail));
        }
        let operator = text(toleration, &["operator"]);
        if !operator.is_empty() && !OPERATORS.contains(&operator) {
            causes.push(Cause::unsupported(
                format!("{at}.operator"),
                operator,
                &OPERATORS,
            ));
        }
        let effect = text(toleration, &["effect"]);
        if !effect.is_empty() && !TOLERATION_EFFECTS.contains(&effect) {
            let field = format!("{at}.effect");
            causes.push(Cause::unsupported(field, effect, &TOLERATION_EFFECTS));
        }
    }
}

/// Expressions in CEL that select devices. Devices are only known to drivers, so the type of
/// `device` is open.
fn selectors(list: &Value, path: &str, causes: &mut Vec<Cause>) {
    let list = items(list);
    if list.len() > MAX_SELECTORS {
        causes.push(too_many(path, list.len(), MAX_SELECTORS));
    }
    let environment = Environment {
        variables: vec![("device", Type::Any(UNKNOWN))],
        objects: &[],
    };
    for (index, selector) in list.iter().enumerate() {
        let field = format!("{path}[{index}].cel.expression");
        let source = text(selector, &["cel", "expression"]);
        if source.trim().is_empty() {
            causes.push(Cause::required(field, ""));
            continue;
        }
        let is_bool = |kind: &Type| matches!(kind, Type::Bool | Type::Any(_));
        if let Err(detail) = compile_as(source, &environment, "bool", is_bool) {
            causes.push(Cause::invalid(field, &source.into(), &detail));
        }
    }
}

fn configs(list: &Value, path: &str, has_requests: bool, causes: &mut Vec<Cause>) {
    let list = items(list);
    if list.len() > MAX_CONFIGS {
        causes.push(too_many(path, list.len(), MAX_CONFIGS));
    }
    for (index, config) in list.iter().enumerate() {
        let at = format!("{path}[{index}]");
        if !has_requests && !config["requests"].is_null() {
            causes.push(Cause::forbidden(format!("{at}.requests"), "Forbidden"));
        }
        let opaque = &config["opaque"];
        if opaque.is_null() {
            causes.push(Cause::required(format!("{at}.opaque"), ""));
            continue;
        }
        let driver = text(opaque, &["driver"]);
        if !is_dns_subdomain(driver) {
            let detail = "must be a DNS subdomain";
            causes.push(Cause::invalid(
                format!("{at}.opaque.driver"),
                &driver.into(),
                detail,
            ));
        }
        if opaque["parameters"].is_null() {
            causes.push(Cause::required(format!("{at}.opaque.parameters"), ""));
        }
    }
}

fn taints(list: &Value, path: &str, causes: &mut Vec<Cause>) {
    for (index, entry) in items(list).iter().enumerate() {
        taint(entry, &format!("{path}[{index}]"), causes);
    }
}

fn taint(taint: &Value, path: &str, causes: &mut Vec<Cause>) {
    let key = text(taint, &["key"]);
    if key.is_empty() {
        causes.push(Cause::required(format!("{path}.key"), ""));
    } else if !is_qualified_name(key) {
        let detail = "must be a name like those of labels";
        causes.push(Cause::invalid(format!("{path}.key"), &key.into(), detail));
    }
    let value = text(taint, &["value"]);
    if !is_label_value(value) {
        let detail = "must be a value like those of labels";
        causes.push(Cause::invalid(
            format!("{path}.value"),
            &value.into(),
            detail,
        ));
    }
    let effect = text(taint, &["effect"]);
    if effect.is_empty() {
        causes.push(Cause::required(format!("{path}.effect"), ""));
    } else if !TAINT_EFFECTS.contains(&effect) {
        causes.push(Cause::unsupported(
            format!("{path}.effect"),
            effect,
            &TAINT_EFFECTS,
        ));
    }
}

fn label_name<'a>(
    item: &'a Value,
    path: &str,
    names: &mut HashSet<&'a str>,
    causes: &mut Vec<Cause>,
) {
    let name = text(item, &["name"]);
    if name.is_empty() {
        causes.push(Cause::required(format!("{path}.name"), ""));
    } else if !is_dns_label(name) {
        let detail = "must be a DNS label";
        causes.push(Cause::invalid(format!("{path}.name"), &name.into(), detail));
    } else if !names.insert(name) {
        causes.push(Cause::duplicate(format!("{path}.name"), name));
    }
}

fn too_many(field: &str, count: usize, limit: usize) -> Cause {
    Cause {
        field: field.to_owned(),
        reason: "FieldValueTooMany",
        message: format!("Too many: {count}: must have at most {limit} items"),
    }
}

/// Whether a Pod waits for devices, which kubelik cannot allocate.
pub(crate) fn claims_devices(pod: &Value) -> bool {
    !items(at(pod, &["spec", "resourceClaims"])).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(check: fn(&Value, &mut Vec<Cause>), object: &Value) -> Vec<String> {
        let mut causes = Vec::new();
        check(object, &mut causes);
        causes.into_iter().map(|cause| cause.field).collect()
    }

    fn claim(requests: Value) -> Value {
        json!({"spec": {"devices": {"requests": requests}}})
    }

    #[test]
    fn requests_get_one_device_by_default() {
        let mut claim = claim(json!([
            {"name": "gpu", "exactly": {"deviceClassName": "gpu.example.com"}},
            {"name": "all", "exactly": {"deviceClassName": "nic.example.com",
                "allocationMode": "All", "tolerations": [{"key": "a"}]}},
            {"name": "any", "firstAvailable": [{"name": "big", "deviceClassName": "a.example.com"}]},
        ]));
        set_claim_defaults(&mut claim);
        let requests = &claim["spec"]["devices"]["requests"];
        assert_eq!(requests[0]["exactly"]["allocationMode"], "ExactCount");
        assert_eq!(requests[0]["exactly"]["count"], 1);
        assert!(requests[1]["exactly"]["count"].is_null());
        assert_eq!(
            requests[1]["exactly"]["tolerations"][0]["operator"],
            "Equal"
        );
        assert_eq!(requests[2]["firstAvailable"][0]["count"], 1);
        assert!(fields(validate_claim, &claim).is_empty());
    }

    #[test]
    fn wrong_requests_are_refused() {
        let claim = claim(json!([
            {"name": "gpu", "exactly": {"deviceClassName": "gpu.example.com", "count": 0}},
            {"name": "gpu", "exactly": {}},
            {"name": "Both", "exactly": {"deviceClassName": "a"},
                "firstAvailable": [{"name": "b", "deviceClassName": "b"}]},
            {"name": "cel", "exactly": {"deviceClassName": "a",
                "selectors": [{"cel": {"expression": "device.driver =="}}]}},
        ]));
        assert_eq!(
            fields(validate_claim, &claim),
            [
                "spec.devices.requests[0].exactly.count",
                "spec.devices.requests[1].name",
                "spec.devices.requests[1].exactly.deviceClassName",
                "spec.devices.requests[2].name",
                "spec.devices.requests[2]",
                "spec.devices.requests[3].exactly.selectors[0].cel.expression",
            ]
        );
    }

    #[test]
    fn classes_select_with_expressions() {
        let class = json!({"spec": {"selectors": [{"cel": {"expression": "1 == 0"}},
            {"cel": {"expression": "device.attributes['example.com'].fast"}}]}});
        assert!(fields(validate_class, &class).is_empty());
        let wrong = json!({"spec": {"selectors": [{"cel": {"expression": "'text'"}}],
            "config": [{"requests": ["a"], "opaque": {"driver": "x.example.com"}}]}});
        assert_eq!(
            fields(validate_class, &wrong),
            [
                "spec.selectors[0].cel.expression",
                "spec.config[0].requests",
                "spec.config[0].opaque.parameters",
            ]
        );
    }

    #[test]
    fn slices_belong_to_one_place() {
        let slice = json!({"spec": {"driver": "dra.example.com", "nodeName": "laptop",
            "pool": {"name": "cluster", "generation": 1, "resourceSliceCount": 1},
            "devices": [{"name": "device-0"}]}});
        assert!(fields(validate_slice, &slice).is_empty());
        let wrong = json!({"spec": {"driver": "dra.example.com", "nodeName": "laptop",
            "allNodes": true, "pool": {"name": "cluster", "resourceSliceCount": 0},
            "devices": [{"name": "a"}, {"name": "a"}]}});
        assert_eq!(
            fields(validate_slice, &wrong),
            [
                "spec.pool.resourceSliceCount",
                "spec",
                "spec.devices[1].name"
            ]
        );
    }

    #[test]
    fn taint_rules_have_a_known_effect() {
        let mut rule = json!({"spec": {"taint": {"key": "testing", "effect": "None"}}});
        set_taint_rule_defaults(&mut rule);
        assert!(rule["spec"]["taint"]["timeAdded"].is_string());
        assert!(fields(validate_taint_rule, &rule).is_empty());
        let wrong = json!({"spec": {"taint": {"key": "testing", "effect": "Sometimes"}}});
        assert_eq!(fields(validate_taint_rule, &wrong), ["spec.taint.effect"]);
        let selector = |pool: &str, device: &str| {
            json!({"spec": {"taint": {"key": "testing", "effect": "None"},
                "deviceSelector": {"pool": pool, "device": device}}})
        };
        let valid = selector("gpu.example.com/node-1", "gpu-0");
        assert!(fields(validate_taint_rule, &valid).is_empty());
        let wrong = selector("a//b", "Bad_Name");
        assert_eq!(
            fields(validate_taint_rule, &wrong),
            ["spec.deviceSelector.pool", "spec.deviceSelector.device"]
        );
    }

    #[test]
    fn taints_of_slices_get_a_time() {
        let mut slice = json!({"spec": {"devices": [{"name": "a", "taints": [{"key": "k"}]}]}});
        set_slice_defaults(&mut slice);
        assert!(slice["spec"]["devices"][0]["taints"][0]["timeAdded"].is_string());
    }

    #[test]
    fn a_count_of_zero_means_one() {
        let mut claim = json!({"spec": {"devices": {"requests": [
            {"name": "a", "exactly": {"deviceClassName": "gpu", "count": 0}},
        ]}}});
        set_claim_defaults(&mut claim);
        assert_eq!(
            claim["spec"]["devices"]["requests"][0]["exactly"]["count"],
            1
        );
    }

    #[test]
    fn reserved_claims_keep_their_devices() {
        let check = |new: &Value, old: &Value| {
            let mut causes = Vec::new();
            validate_claim_status_update(new, old, &mut causes);
            causes
                .iter()
                .map(|cause| cause.field.clone())
                .collect::<Vec<_>>()
        };
        let none = json!({});
        let reserved =
            json!({"status": {"reservedFor": [{"resource": "pods", "name": "p", "uid": "1"}]}});
        assert_eq!(check(&reserved, &none), ["status.reservedFor"]);
        let allocated = json!({"status": {"allocation": {"devices": {"results": []}},
            "reservedFor": [{"resource": "pods", "name": "p", "uid": "1"}]}});
        assert!(check(&allocated, &none).is_empty());
        let other = json!({"status": {"allocation": {"nodeSelector": {}},
            "reservedFor": [{"resource": "pods", "name": "p", "uid": "1"}]}});
        assert_eq!(check(&other, &allocated), ["status.allocation"]);
        assert_eq!(
            check(&reserved, &allocated),
            ["status.reservedFor", "status.allocation"]
        );
        assert!(check(&none, &allocated).is_empty());
    }
}
