//! Translates NetworkPolicies to rules in the firewall of the kernel.
//!
//! All packets between two Pods, and between Pods and other hosts, are forwarded by this node, after
//! addresses of Services were translated. Processes of the node itself can always connect to Pods, as
//! upstream demands, because they check whether Pods work.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::net::Ipv4Addr;

use serde_json::Value;

use super::proxy::{is_pod_address, network, set};
use super::spec::uses_host_network;
use crate::api::document::{at, is_deleting, items, name, text};
use crate::api::matches_labels;

/// The number of characters that nft accepts in a comment.
const MAX_COMMENT: usize = 128;

/// The objects that decide which connections are possible.
#[derive(Default)]
pub(super) struct Objects {
    pub(super) policies: Vec<Value>,
    pub(super) pods: Vec<Value>,
    pub(super) namespaces: Vec<Value>,
}

/// A Pod with an own address.
struct Member<'a> {
    address: Ipv4Addr,
    pod: &'a Value,
    namespace: &'a str,
    namespace_labels: &'a Value,
}

impl Member<'_> {
    fn is_selected(&self, selector: &Value) -> bool {
        matches_labels(selector, at(self.pod, &["metadata", "labels"])).unwrap_or(false)
    }

    /// The numbers of its ports with this name.
    fn ports(&self, port_name: &str, protocol: &str) -> impl Iterator<Item = u64> {
        // Other init containers have ended before the Pod is of use to anybody.
        let sidecars = items(at(self.pod, &["spec", "initContainers"]))
            .iter()
            .filter(|container| text(container, &["restartPolicy"]) == "Always");
        items(at(self.pod, &["spec", "containers"]))
            .iter()
            .chain(sidecars)
            .flat_map(|container| items(&container["ports"]))
            .filter(move |port| {
                text(port, &["name"]) == port_name && text(port, &["protocol"]) == protocol
            })
            .filter_map(|port| port["containerPort"].as_u64())
    }
}

fn members(objects: &Objects) -> Vec<Member<'_>> {
    let namespaces = objects.namespaces.iter();
    let labels: BTreeMap<_, _> = namespaces
        .map(|namespace| (name(namespace), at(namespace, &["metadata", "labels"])))
        .collect();
    let pods = objects.pods.iter().filter(|pod| {
        let phase = text(pod, &["status", "phase"]);
        !uses_host_network(pod) && !["Succeeded", "Failed"].contains(&phase)
    });
    pods.filter_map(|pod| {
        let address = text(pod, &["status", "podIP"]).parse().ok()?;
        let namespace = text(pod, &["metadata", "namespace"]);
        is_pod_address(address).then_some(Member {
            address,
            pod,
            namespace,
            namespace_labels: labels.get(namespace).copied().unwrap_or(&Value::Null),
        })
    })
    .collect()
}

/// One of the two directions of a policy, from the view of the Pods that it selects.
struct Direction {
    kind: &'static str,
    /// The field with the rules, which is also part of the names of chains.
    rules: &'static str,
    peers: &'static str,
    /// The fields of a packet with the address of the Pod and that of its peer.
    own: &'static str,
    other: &'static str,
}

const DIRECTIONS: [Direction; 2] = [
    Direction {
        kind: "Ingress",
        rules: "ingress",
        peers: "from",
        own: "daddr",
        other: "saddr",
    },
    Direction {
        kind: "Egress",
        rules: "egress",
        peers: "to",
        own: "saddr",
        other: "daddr",
    },
];

/// Write the sets and chains for all policies. Empty if there are none.
pub(super) fn rules(objects: &Objects) -> String {
    let policies: Vec<_> = objects
        .policies
        .iter()
        .filter(|policy| !is_deleting(policy))
        .collect();
    if policies.is_empty() {
        return String::new();
    }
    let members = members(objects);
    let mut result = String::new();
    let mut isolated = BTreeSet::new();
    for direction in &DIRECTIONS {
        let label = direction.rules;
        let mut by_address: BTreeMap<Ipv4Addr, Vec<usize>> = BTreeMap::new();
        for (index, policy) in policies.iter().enumerate() {
            let spec = &policy["spec"];
            let kinds = items(at(spec, &["policyTypes"]));
            if !kinds.iter().any(|kind| kind == direction.kind) {
                continue;
            }
            let namespace = text(policy, &["metadata", "namespace"]);
            let selected: Vec<_> = members
                .iter()
                .filter(|member| {
                    member.namespace == namespace && member.is_selected(&spec["podSelector"])
                })
                .collect();
            if selected.is_empty() {
                continue;
            }
            // A longer comment would make all rules invalid.
            let comment: String = format!("{namespace}/{}", name(policy))
                .chars()
                .take(MAX_COMMENT)
                .collect();
            let lines = policy_lines(policy, direction, &selected, &members);
            let _ = writeln!(
                result,
                "    chain {label}_policy_{index} {{\n        comment \"{comment}\"\n{lines}    }}",
            );
            for member in selected {
                by_address.entry(member.address).or_default().push(index);
            }
        }

        // Many Pods have the same policies, for example all of a Deployment.
        let mut groups: BTreeMap<&[usize], usize> = BTreeMap::new();
        for policies in by_address.values() {
            let next = groups.len();
            groups.entry(policies).or_insert(next);
        }
        for (policies, group) in &groups {
            let _ = writeln!(result, "    chain {label}_pods_{group} {{");
            for index in *policies {
                let _ = writeln!(result, "        jump {label}_policy_{index}");
            }
            result.push_str("        drop\n    }\n");
        }
        let elements = by_address.iter().map(|(address, policies)| {
            format!("{address} : goto {label}_pods_{}", groups[&policies[..]])
        });
        result += &set(&format!("map {label}"), "ipv4_addr : verdict", elements);
        isolated.extend(by_address.into_keys());
    }
    // Pods can always connect to themselves, also through a Service.
    let elements = isolated
        .iter()
        .map(|address| format!("{address} . {address}"));
    result += &set("set themselves", "ipv4_addr . ipv4_addr", elements);
    for (label, hook, priority, field, map) in [
        ("egress", "forward", "filter", "saddr", "egress"),
        ("ingress", "forward", "filter + 1", "daddr", "ingress"),
        // Connections of Pods to the node, for example to the API.
        ("node", "input", "filter - 1", "saddr", "egress"),
    ] {
        let _ = writeln!(
            result,
            "    chain {label}_filter {{
        type filter hook {hook} priority {priority}
        ct state {{ established, related }} accept
        ip saddr . ip daddr @themselves accept
        ip {field} vmap @{map}
    }}"
        );
    }
    result
}

/// Write the rules that accept what a policy allows.
fn policy_lines(
    policy: &Value,
    direction: &Direction,
    selected: &[&Member],
    members: &[Member],
) -> String {
    let namespace = text(policy, &["metadata", "namespace"]);
    let mut lines = String::new();
    for rule in items(at(policy, &["spec", direction.rules])) {
        let peers = items(at(rule, &[direction.peers]));
        let mut sources = Vec::new();
        let mut addresses = BTreeSet::new();
        for peer in peers {
            let block = at(peer, &["ipBlock"]);
            if block.is_null() {
                let found = members
                    .iter()
                    .filter(|member| is_peer(member, peer, namespace));
                addresses.extend(found.map(|member| member.address.to_string()));
            } else if let Some(range) = network(text(block, &["cidr"])) {
                let mut source = format!("ip {} {range} ", direction.other);
                let excepted = items(at(block, &["except"])).iter();
                for range in excepted.filter_map(|range| network(range.as_str()?)) {
                    let _ = write!(source, "ip {} != {range} ", direction.other);
                }
                sources.push(source);
            }
        }
        if peers.is_empty() {
            sources.push(String::new());
        }
        if !addresses.is_empty() {
            let addresses = addresses.into_iter().collect::<Vec<_>>().join(", ");
            sources.push(format!("ip {} {{ {addresses} }} ", direction.other));
        }

        let ports = items(at(rule, &["ports"]));
        let mut targets: Vec<_> = ports
            .iter()
            .filter_map(|port| {
                // Names of ports belong to the Pod that accepts the connection.
                if direction.own == "daddr" {
                    port_match(port, selected.iter().copied())
                } else {
                    port_match(port, members.iter())
                }
            })
            .collect();
        if ports.is_empty() {
            targets.push(String::new());
        }
        for source in &sources {
            for target in &targets {
                let _ = writeln!(lines, "        {source}{target}accept");
            }
        }
    }
    lines
}

fn is_peer(member: &Member, peer: &Value, namespace: &str) -> bool {
    let (pods, namespaces) = (at(peer, &["podSelector"]), at(peer, &["namespaceSelector"]));
    let is_in_namespace = if namespaces.is_null() {
        member.namespace == namespace
    } else {
        matches_labels(namespaces, member.namespace_labels).unwrap_or(false)
    };
    is_in_namespace && (pods.is_null() || member.is_selected(pods))
}

/// Write the condition for a port of a rule. `None` if no Pod has a port with its name.
fn port_match<'a>(port: &Value, targets: impl Iterator<Item = &'a Member<'a>>) -> Option<String> {
    let protocol = match text(port, &["protocol"]) {
        "" => "TCP",
        protocol => protocol,
    };
    let lower = protocol.to_lowercase();
    let number = at(port, &["port"]);
    if number.is_null() {
        return Some(format!("meta l4proto {lower} "));
    }
    if let Some(first) = number.as_u64() {
        return Some(match at(port, &["endPort"]).as_u64() {
            Some(last) if last > first => format!("{lower} dport {first}-{last} "),
            _ => format!("{lower} dport {first} "),
        });
    }
    let port_name = number.as_str()?;
    let found: BTreeSet<_> = targets
        .flat_map(|member| {
            let ports = member.ports(port_name, protocol);
            ports.map(|port| format!("{} . {port}", member.address))
        })
        .collect();
    let found = found.into_iter().collect::<Vec<_>>().join(", ");
    (!found.is_empty()).then(|| format!("ip daddr . {lower} dport {{ {found} }} "))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn pod(name: &str, namespace: &str, address: &str) -> Value {
        json!({
            "metadata": {"name": name, "namespace": namespace, "labels": {"app": name}},
            "spec": {"containers": [{"ports": [
                {"name": "http", "containerPort": 8080, "protocol": "TCP"},
            ]}]},
            "status": {"podIP": address, "phase": "Running"},
        })
    }

    fn objects(specs: &[Value]) -> Objects {
        let mut on_host = pod("host", "a", "10.42.0.9");
        on_host["spec"]["hostNetwork"] = true.into();
        let namespace = |name: &str| json!({"metadata": {"name": name, "labels": {"team": name}}});
        let policies = specs.iter().enumerate().map(|(index, spec)| {
            let name = format!("policy-{index}");
            json!({"metadata": {"name": name, "namespace": "a"}, "spec": spec})
        });
        Objects {
            policies: policies.collect(),
            pods: vec![
                pod("web", "a", "10.42.0.2"),
                pod("db", "a", "10.42.0.3"),
                pod("web", "b", "10.42.0.4"),
                pod("new", "a", ""),
                on_host,
            ],
            namespaces: vec![namespace("a"), namespace("b")],
        }
    }

    #[test]
    fn policies_become_rules() {
        let app = |name: &str| json!({"matchLabels": {"app": name}});
        let ingress = json!({
            "podSelector": app("web"),
            "policyTypes": ["Ingress"],
            "ingress": [
                {
                    "from": [
                        {"podSelector": app("db")},
                        {"namespaceSelector": {"matchLabels": {"team": "b"}}},
                        {"ipBlock": {"cidr": "192.0.2.0/24", "except": ["192.0.2.0/28"]}},
                        {"ipBlock": {"cidr": "2001:db8::/32"}},
                    ],
                    "ports": [
                        {"protocol": "TCP", "port": "http"},
                        {"protocol": "TCP", "port": "unknown"},
                        {"protocol": "UDP", "port": 53, "endPort": 60},
                    ],
                },
                {"ports": [{"protocol": "SCTP"}]},
            ],
        });
        let closed = json!({"podSelector": {}, "policyTypes": ["Ingress", "Egress"]});
        let open = json!({
            "podSelector": app("db"),
            "policyTypes": ["Egress"],
            "egress": [{}],
        });
        let table = rules(&objects(&[ingress, closed, open]));
        super::super::proxy::check_table(&table);
        for part in [
            "ip saddr { 10.42.0.3, 10.42.0.4 } ip daddr . tcp dport { 10.42.0.2 . 8080 } accept",
            "ip saddr { 10.42.0.3, 10.42.0.4 } udp dport 53-60 accept",
            "ip saddr 192.0.2.0/24 ip saddr != 192.0.2.0/28 udp dport 53-60 accept",
            "        meta l4proto sctp accept",
            "jump ingress_policy_0\n        jump ingress_policy_1\n        drop",
            "jump egress_policy_1\n        jump egress_policy_2\n        drop",
            "comment \"a/policy-2\"\n        accept",
            "elements = { 10.42.0.2 . 10.42.0.2, 10.42.0.3 . 10.42.0.3 }",
        ] {
            assert!(table.contains(part), "{part}\n{table}");
        }
        for part in ["unknown", "2001", "10.42.0.9", "10.42.0.4 : goto"] {
            assert!(!table.contains(part), "{part}\n{table}");
        }
    }

    #[test]
    fn long_names_do_not_break_the_rules() {
        let policy = json!({"podSelector": {}, "policyTypes": ["Ingress"]});
        let mut objects = objects(&[policy]);
        objects.policies[0]["metadata"]["name"] = "x".repeat(253).into();
        let table = rules(&objects);
        assert!(table.contains("comment \"a/xxx"), "{table}");
        super::super::proxy::check_table(&table);
    }

    #[test]
    fn ports_of_sidecars_have_names() {
        let mut pod = pod("web", "a", "10.42.0.2");
        let port =
            |number: u16| json!([{"name": "proxy", "containerPort": number, "protocol": "TCP"}]);
        pod["spec"]["initContainers"] = json!([
            {"ports": port(1)},
            {"ports": port(9090), "restartPolicy": "Always"},
        ]);
        let objects = Objects {
            pods: vec![pod],
            ..Objects::default()
        };
        let ports: Vec<_> = members(&objects)[0].ports("proxy", "TCP").collect();
        assert_eq!(ports, [9090]);
    }

    #[test]
    fn nothing_is_filtered_without_policies() {
        assert!(rules(&objects(&[])).is_empty());
        let unused = json!({
            "podSelector": {"matchLabels": {"app": "x"}},
            "policyTypes": ["Ingress"],
        });
        let table = rules(&objects(&[unused]));
        assert!(!table.contains("drop"), "{table}");
        super::super::proxy::check_table(&table);
    }
}
