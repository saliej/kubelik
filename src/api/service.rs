//! Defaults, rules, and allocated numbers for Services and their endpoints.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};
use std::ops::RangeInclusive;

use serde_json::{Value, json};
use uuid::Uuid;

use super::document::{at, items, name, set_default, text};
use super::error::Cause;
use super::validation::{is_dns_label, is_dns_subdomain, labels, one_of};

/// Services have addresses from 10.43.0.0/16. The numbers here are offsets in this network.
pub(crate) const NETWORK: u32 = u32::from_be_bytes([10, 43, 0, 0]);
pub(crate) const NETWORK_PREFIX: u8 = 16;
/// Where Pods find the API server.
pub(crate) const API_ADDRESS: Ipv4Addr = Ipv4Addr::new(10, 43, 0, 1);
const ADDRESSES: RangeInclusive<u32> = 1..=65534;
/// The offset of [`API_ADDRESS`], which is reserved.
const API_OFFSET: u32 = 1;
/// Services that do not ask for a certain address get one outside of this range first, so that users
/// can choose numbers from it without conflicts.
const CHOSEN_ADDRESSES: RangeInclusive<u32> = 1..=255;
const NODE_PORTS: RangeInclusive<u32> = 30000..=32767;
/// The same for ports.
const CHOSEN_NODE_PORTS: RangeInclusive<u32> = 30000..=30085;

const HEADLESS: &str = "None";
const PROTOCOLS: [&str; 3] = ["SCTP", "TCP", "UDP"];

pub(super) fn set_defaults(service: &mut Value) {
    let Some(spec) = service.get_mut("spec").filter(|spec| spec.is_object()) else {
        return;
    };
    set_default(spec, "type", "ClusterIP");
    set_default(spec, "sessionAffinity", "None");
    if spec["sessionAffinity"] == "ClientIP" {
        let config = json!({"clientIP": {"timeoutSeconds": 10800}});
        set_default(spec, "sessionAffinityConfig", config);
    }
    for port in spec
        .get_mut("ports")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        set_default(port, "protocol", "TCP");
        let number = port["port"].clone();
        if at(port, &["targetPort"]) == "" || at(port, &["targetPort"]) == 0 {
            port["targetPort"] = Value::Null;
        }
        set_default(port, "targetPort", number);
    }
    if spec["type"] == "ExternalName" {
        return;
    }
    set_default(spec, "internalTrafficPolicy", "Cluster");
    set_default(spec, "ipFamilies", json!(["IPv4"]));
    set_default(spec, "ipFamilyPolicy", "SingleStack");
    if is_external(spec) {
        set_default(spec, "externalTrafficPolicy", "Cluster");
    }
    if spec["type"] == "LoadBalancer" {
        set_default(spec, "allocateLoadBalancerNodePorts", true);
    }
}

/// Whether a Service can be reached from outside of the cluster.
fn is_external(spec: &Value) -> bool {
    ["NodePort", "LoadBalancer"].contains(&text(spec, &["type"]))
}

fn needs_health_port(spec: &Value) -> bool {
    spec["type"] == "LoadBalancer" && at(spec, &["externalTrafficPolicy"]) == "Local"
}

/// Give a Service its address and its ports on the node, or check those that it asks for.
///
/// `old` is the previous version of the Service, and `all` are the present Services.
pub(super) fn allocate(service: &mut Value, old: Option<&Value>, all: &[Value]) -> Vec<Cause> {
    let mut causes = Vec::new();
    let is_api = name(service) == "kubernetes" && service["metadata"]["namespace"] == "default";
    let uid = service["metadata"]["uid"].clone();
    let old = old.map_or(&Value::Null, |old| at(old, &["spec"]));
    let Some(spec) = service.get_mut("spec").filter(|spec| spec.is_object()) else {
        return causes;
    };
    let others: Vec<_> = all
        .iter()
        .filter(|other| other["metadata"]["uid"] != uid)
        .map(|other| at(other, &["spec"]))
        .collect();

    // Nothing of the previous type stays. Values that the request adds are reported later.
    let mut outdated = Vec::new();
    if spec["type"] == "ExternalName" {
        outdated.extend(["clusterIP", "clusterIPs", "ipFamilies", "ipFamilyPolicy"]);
        outdated.push("internalTrafficPolicy");
    }
    if !is_external(spec) {
        outdated.push("externalTrafficPolicy");
    }
    if spec["type"] != "LoadBalancer" {
        outdated.push("allocateLoadBalancerNodePorts");
    }
    if spec["sessionAffinity"] != "ClientIP" {
        outdated.push("sessionAffinityConfig");
    }
    for key in outdated {
        if at(spec, &[key]) == at(old, &[key]) {
            spec[key] = Value::Null;
        }
    }
    if spec["type"] != "ExternalName" {
        allocate_address(spec, old, &others, is_api, &mut causes);
    }
    allocate_ports(spec, old, &others, &mut causes);
    if let Some(fields) = spec.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
    }
    causes
}

fn allocate_address(
    spec: &mut Value,
    old: &Value,
    others: &[&Value],
    is_api: bool,
    causes: &mut Vec<Cause>,
) {
    let present = text(old, &["clusterIP"]);
    if text(spec, &["clusterIP"]).is_empty() {
        let first = items(at(spec, &["clusterIPs"])).first();
        let first = first.and_then(Value::as_str).unwrap_or(present);
        spec["clusterIP"] = first.into();
    }
    let addresses = others.iter();
    let addresses = addresses.filter_map(|other| offset(text(other, &["clusterIP"])));
    let mut used: HashSet<_> = addresses.collect();
    if !is_api {
        used.insert(API_OFFSET);
    }
    let requested = text(spec, &["clusterIP"]);
    if requested.is_empty() {
        match find_free(&ADDRESSES, &CHOSEN_ADDRESSES, |offset| {
            !used.contains(&offset)
        }) {
            Some(offset) => {
                spec["clusterIP"] = Ipv4Addr::from(NETWORK + offset).to_string().into();
            }
            None => causes.push(Cause::invalid(
                "spec.clusterIP",
                &json!(""),
                "failed to allocate an address: all are in use",
            )),
        }
    } else if requested != present && offset(requested).is_some_and(|offset| used.contains(&offset))
    {
        let detail = "failed to allocate IP: provided IP is already allocated";
        causes.push(Cause::invalid("spec.clusterIP", &spec["clusterIP"], detail));
    }
    if at(spec, &["clusterIPs"]).is_null() || spec["clusterIPs"] == old["clusterIPs"] {
        spec["clusterIPs"] = json!([spec["clusterIP"]]);
    }
}

/// The position of an address in the network for Services.
fn offset(address: &str) -> Option<u32> {
    let address: Ipv4Addr = address.parse().ok()?;
    let offset = u32::from(address).checked_sub(NETWORK)?;
    ADDRESSES.contains(&offset).then_some(offset)
}

/// Find a free number in `all`, with those in `last` only if there is no other one.
fn find_free(
    all: &RangeInclusive<u32>,
    last: &RangeInclusive<u32>,
    is_free: impl Fn(u32) -> bool,
) -> Option<u32> {
    let first = last.end() + 1;
    let count = all.end() - last.end();
    // Random numbers are not used again soon, when others still remember their previous owner.
    let random = u32::from_be_bytes(Uuid::new_v4().as_bytes()[..4].try_into().ok()?);
    let start = random % count;
    let preferred = (0..count).map(|step| first + (start + step) % count);
    preferred
        .chain(last.clone())
        .find(|number| is_free(*number))
}

fn allocate_ports(spec: &mut Value, old: &Value, others: &[&Value], causes: &mut Vec<Cause>) {
    let used: HashSet<_> = others.iter().flat_map(|other| node_ports(other)).collect();
    let old_ports = items(at(old, &["ports"]));
    let mut own: HashSet<(String, u32)> = HashSet::new();

    let has_ports = is_external(spec);
    let can_allocate = spec["type"] == "NodePort"
        || at(spec, &["allocateLoadBalancerNodePorts"]) != &Value::Bool(false);
    let mut ports = spec["ports"].take();
    let list = ports.as_array_mut().into_iter().flatten().enumerate();
    let mut missing = Vec::new();
    for (index, port) in list {
        let same =
            |other: &&Value| other["port"] == port["port"] && other["protocol"] == port["protocol"];
        let previous = old_ports.iter().find(same).map(|port| &port["nodePort"]);
        let previous = previous.unwrap_or(&Value::Null);
        if !has_ports {
            // The Service had another type before.
            if port["nodePort"] == *previous {
                remove(port, "nodePort");
            }
            continue;
        }
        if is_unset(&port["nodePort"]) {
            if previous.is_null() {
                remove(port, "nodePort");
                missing.push(index);
                continue;
            }
            port["nodePort"] = previous.clone();
        }
        let protocol = text(port, &["protocol"]).to_owned();
        let number = port["nodePort"].as_u64();
        let number = number.and_then(|number| u32::try_from(number).ok());
        let Some(number) = number.filter(|number| NODE_PORTS.contains(number)) else {
            continue;
        };
        let key = (protocol, number);
        if used.contains(&key) || !own.insert(key) {
            causes.push(Cause::invalid(
                format!("spec.ports[{index}].nodePort"),
                &port["nodePort"],
                "provided port is already allocated",
            ));
        }
    }
    // A new port is free for all protocols.
    let numbers: HashSet<_> = used.iter().map(|(_, number)| *number).collect();
    let mut own: HashSet<_> = own.into_iter().map(|(_, number)| number).collect();
    let mut allocate = |field: String| {
        let number = find_free(&NODE_PORTS, &CHOSEN_NODE_PORTS, |number| {
            !numbers.contains(&number) && !own.contains(&number)
        });
        match number {
            Some(number) => {
                own.insert(number);
            }
            None => causes.push(Cause::invalid(
                field,
                &json!(0),
                "failed to allocate a port: all are in use",
            )),
        }
        number
    };
    if can_allocate {
        for index in missing {
            if let Some(number) = allocate(format!("spec.ports[{index}].nodePort")) {
                ports[index]["nodePort"] = number.into();
            }
        }
    }
    spec["ports"] = ports;

    let key = "healthCheckNodePort";
    if !needs_health_port(spec) {
        remove(spec, key);
    } else if is_unset(&spec[key]) {
        let previous = old[key].clone();
        spec[key] = if previous.is_null() {
            allocate(format!("spec.{key}")).into()
        } else {
            previous
        };
    } else if spec[key] != old[key] {
        let number = spec[key].as_u64();
        let number = number.and_then(|number| u32::try_from(number).ok());
        let own = |port: &Value| port["protocol"] == "TCP" && port["nodePort"] == spec[key];
        let detail = match number.filter(|number| NODE_PORTS.contains(number)) {
            None => {
                "provided port is not in the valid range. The range of valid ports is 30000-32767"
            }
            Some(number)
                if used.contains(&("TCP".to_owned(), number))
                    || items(&spec["ports"]).iter().any(own) =>
            {
                "provided port is already allocated"
            }
            Some(_) => return,
        };
        causes.push(Cause::invalid(format!("spec.{key}"), &spec[key], detail));
    }
}

/// Whether the server has to choose a port.
fn is_unset(port: &Value) -> bool {
    port.is_null() || *port == 0
}

fn remove(document: &mut Value, key: &str) {
    if let Some(fields) = document.as_object_mut() {
        fields.remove(key);
    }
}

/// The ports of the node that a Service uses.
fn node_ports(spec: &Value) -> impl Iterator<Item = (String, u32)> {
    let number = |value: &Value| u32::try_from(value.as_u64()?).ok();
    let health = number(at(spec, &["healthCheckNodePort"])).map(|port| ("TCP".to_owned(), port));
    items(at(spec, &["ports"]))
        .iter()
        .filter_map(move |port| {
            Some((
                text(port, &["protocol"]).to_owned(),
                number(&port["nodePort"])?,
            ))
        })
        .chain(health)
}

pub(super) fn validate(service: &Value, causes: &mut Vec<Cause>) {
    if !name(service).is_empty() && !is_dns_label(name(service)) {
        let detail = "must be a DNS label, because it is part of host names";
        let value = &service["metadata"]["name"];
        causes.push(Cause::invalid("metadata.name", value, detail));
    }
    let spec = at(service, &["spec"]);
    for (key, allowed) in [
        (
            "type",
            &["ClusterIP", "ExternalName", "LoadBalancer", "NodePort"][..],
        ),
        ("sessionAffinity", &["ClientIP", "None"]),
        ("internalTrafficPolicy", &["Cluster", "Local"]),
        ("externalTrafficPolicy", &["Cluster", "Local"]),
        ("ipFamilyPolicy", &["PreferDualStack", "SingleStack"]),
    ] {
        one_of(spec, &[key], &format!("spec.{key}"), allowed, causes);
    }
    labels(at(spec, &["selector"]), "spec.selector", causes);
    if !is_external(spec) && !at(spec, &["externalTrafficPolicy"]).is_null() {
        let detail = "may only be set for externally-accessible services";
        let field = "spec.externalTrafficPolicy";
        causes.push(Cause::invalid(
            field,
            &spec["externalTrafficPolicy"],
            detail,
        ));
    }
    for (index, address) in items(at(spec, &["externalIPs"])).iter().enumerate() {
        let is_valid = address
            .as_str()
            .is_some_and(|address| address.parse().is_ok_and(|address| !is_special(address)));
        if !is_valid {
            let field = format!("spec.externalIPs[{index}]");
            causes.push(Cause::invalid(field, address, SPECIAL));
        }
    }

    let address = at(spec, &["clusterIP"]);
    if spec["type"] == "ExternalName" {
        if !address.is_null() && address != "" {
            let detail = "may not be set for ExternalName services";
            causes.push(Cause::forbidden("spec.clusterIP", detail));
        }
        let target = at(spec, &["externalName"]);
        let host = target.as_str().unwrap_or_default();
        if host.is_empty() {
            causes.push(Cause::required("spec.externalName", ""));
        } else if !is_dns_subdomain(host.strip_suffix('.').unwrap_or(host)) {
            causes.push(Cause::invalid(
                "spec.externalName",
                target,
                "must be a host name",
            ));
        }
    } else {
        validate_address(spec, causes);
    }
    validate_ports(spec, causes);
}

fn validate_address(spec: &Value, causes: &mut Vec<Cause>) {
    let address = at(spec, &["clusterIP"]);
    let is_headless = address == HEADLESS;
    if is_headless && is_external(spec) {
        let detail = "may not be set to 'None' for NodePort and LoadBalancer services";
        causes.push(Cause::invalid("spec.clusterIP", address, detail));
    } else if !is_headless
        && address
            .as_str()
            .is_some_and(|address| !address.is_empty() && offset(address).is_none())
    {
        let detail = "must be 'None' or an address in the range 10.43.0.0/16";
        causes.push(Cause::invalid("spec.clusterIP", address, detail));
    }
    let list = at(spec, &["clusterIPs"]);
    if !list.is_null() && *list != json!([address]) {
        let detail = "must only contain the same value as `clusterIP`";
        causes.push(Cause::invalid("spec.clusterIPs", list, detail));
    }
    let families = at(spec, &["ipFamilies"]);
    if !families.is_null() && *families != json!(["IPv4"]) {
        let detail = "kubelik only supports IPv4";
        causes.push(Cause::invalid("spec.ipFamilies", families, detail));
    }
}

fn validate_ports(spec: &Value, causes: &mut Vec<Cause>) {
    let ports = items(at(spec, &["ports"]));
    let needs_ports = spec["type"] != "ExternalName" && at(spec, &["clusterIP"]) != HEADLESS;
    if ports.is_empty() && needs_ports {
        causes.push(Cause::required("spec.ports", ""));
    }
    let mut names = HashSet::new();
    let mut numbers = HashSet::new();
    for (index, port) in ports.iter().enumerate() {
        let field = format!("spec.ports[{index}]");
        let port_name = text(port, &["name"]);
        if port_name.is_empty() {
            if ports.len() > 1 {
                causes.push(Cause::required(format!("{field}.name"), ""));
            }
        } else if !is_dns_label(port_name) {
            let detail = "must be a DNS label";
            causes.push(Cause::invalid(
                format!("{field}.name"),
                &port["name"],
                detail,
            ));
        } else if !names.insert(port_name) {
            causes.push(Cause::duplicate(format!("{field}.name"), port_name));
        }
        one_of(
            port,
            &["protocol"],
            &format!("{field}.protocol"),
            &PROTOCOLS,
            causes,
        );
        let is_port = |value: &Value| {
            value
                .as_i64()
                .is_some_and(|number| (1..=65535).contains(&number))
        };
        let detail = "must be between 1 and 65535, inclusive";
        if !is_port(&port["port"]) {
            causes.push(Cause::invalid(
                format!("{field}.port"),
                &port["port"],
                detail,
            ));
        }
        let target = &port["targetPort"];
        let is_name = target.as_str().is_some_and(is_dns_label);
        if !target.is_null() && !is_port(target) && !is_name {
            causes.push(Cause::invalid(
                format!("{field}.targetPort"),
                target,
                "must be between 1 and 65535, or the name of a port",
            ));
        }
        let key = (text(port, &["protocol"]), port["port"].as_i64());
        if !numbers.insert(key) {
            causes.push(Cause::duplicate(
                &field,
                &format!("{}/{}", port["port"], key.0),
            ));
        }
        let node_port = at(port, &["nodePort"]);
        let Some(number) = node_port.as_i64().filter(|number| *number != 0) else {
            continue;
        };
        let field = format!("{field}.nodePort");
        if !is_external(spec) {
            let detail = "may not be used when `type` is 'ClusterIP' or 'ExternalName'";
            causes.push(Cause::forbidden(field, detail));
        } else if u32::try_from(number).map_or(true, |number| !NODE_PORTS.contains(&number)) {
            let detail = "provided port is not in the valid range: 30000-32767";
            causes.push(Cause::invalid(field, node_port, detail));
        }
    }
}

/// The address stays the same, unless the Service had none or loses it.
pub(super) fn validate_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let path = ["spec", "clusterIP"];
    let is_external_name = |service: &Value| at(service, &["spec", "type"]) == "ExternalName";
    if !is_external_name(new) && !is_external_name(old) && at(new, &path) != at(old, &path) {
        causes.push(Cause::invalid(
            "spec.clusterIP",
            at(new, &path),
            "field is immutable",
        ));
    }
}

const SPECIAL: &str =
    "must be a valid IP address that is not unspecified, loopback, link-local, or multicast";

/// Whether an address means something else on each machine, so that Services must not lead there.
pub(crate) fn is_special(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(address) => {
            address.is_unspecified()
                || address.is_loopback()
                || address.is_link_local()
                || address.is_multicast()
        }
        IpAddr::V6(address) => {
            address.is_unspecified()
                || address.is_loopback()
                || address.is_unicast_link_local()
                || address.is_multicast()
        }
    }
}

pub(super) fn validate_slice(slice: &Value, causes: &mut Vec<Cause>) {
    if at(slice, &["addressType"]).is_null() {
        causes.push(Cause::required("addressType", ""));
    }
    let types = ["FQDN", "IPv4", "IPv6"];
    one_of(slice, &["addressType"], "addressType", &types, causes);
    for (index, endpoint) in items(at(slice, &["endpoints"])).iter().enumerate() {
        let field = format!("endpoints[{index}].addresses");
        let addresses = items(at(endpoint, &["addresses"]));
        if addresses.is_empty() {
            causes.push(Cause::required(field, ""));
            continue;
        }
        for (index, address) in addresses.iter().enumerate() {
            let value = address.as_str().unwrap_or_default();
            let is_valid = match text(slice, &["addressType"]) {
                "IPv4" => value.parse::<Ipv4Addr>().is_ok(),
                "FQDN" => is_dns_subdomain(value),
                _ => value.parse::<IpAddr>().is_ok(),
            };
            let field = format!("{field}[{index}]");
            if !is_valid {
                let detail = "does not fit `addressType`";
                causes.push(Cause::invalid(field, address, detail));
            } else if value.parse().is_ok_and(is_special) {
                causes.push(Cause::invalid(field, address, SPECIAL));
            }
        }
    }
}

pub(super) fn validate_slice_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    if new["addressType"] != old["addressType"] {
        let detail = "field is immutable";
        causes.push(Cause::invalid("addressType", &new["addressType"], detail));
    }
}

pub(super) fn validate_endpoints(endpoints: &Value, causes: &mut Vec<Cause>) {
    for (index, subset) in items(at(endpoints, &["subsets"])).iter().enumerate() {
        for key in ["addresses", "notReadyAddresses"] {
            for (position, address) in items(at(subset, &[key])).iter().enumerate() {
                let is_valid = text(address, &["ip"])
                    .parse::<IpAddr>()
                    .is_ok_and(|address| !is_special(address));
                if !is_valid {
                    causes.push(Cause::invalid(
                        format!("subsets[{index}].{key}[{position}].ip"),
                        &address["ip"],
                        SPECIAL,
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ADDRESSES, API_OFFSET, CHOSEN_ADDRESSES, find_free, offset};

    #[test]
    fn numbers_for_users_are_allocated_last() {
        let (all, last) = (1..=20, 1..=5);
        for _ in 0..100 {
            let number = find_free(&all, &last, |_| true).expect("number");
            assert!((6..=20).contains(&number));
        }
        assert_eq!(find_free(&all, &last, |number| number == 7), Some(7));
        assert_eq!(
            find_free(&all, &last, |number| number < 6 && number > 2),
            Some(3)
        );
        assert_eq!(find_free(&all, &last, |_| false), None);
    }

    #[test]
    fn only_host_addresses_of_the_network_are_valid() {
        assert_eq!(offset("10.43.0.1"), Some(API_OFFSET));
        assert_eq!(offset("10.43.0.255"), Some(*CHOSEN_ADDRESSES.end()));
        assert_eq!(offset("10.43.255.254"), Some(*ADDRESSES.end()));
        for address in [
            "10.43.0.0",
            "10.43.255.255",
            "10.42.0.1",
            "10.44.0.1",
            "None",
            "::1",
        ] {
            assert_eq!(offset(address), None, "{address}");
        }
    }
}
