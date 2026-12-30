//! Leads connections for Services to their Pods, with rules in the firewall of the kernel.
//!
//! All rules are in one table, which is replaced at once whenever Services or their endpoints change.
//! Existing connections continue, because the kernel remembers where they lead.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until};
use tracing::{info, warn};

use super::containerd::{POD_NETWORK, Runtime};
use super::namespace::Port;
use super::netlink::{Flow, add_loopback_address, forget_flows};
use super::{Error, RETRY, Settings, blocking, policy};
use crate::api::document::{at, is_deleting, items, name, text};
use crate::api::service::{API_ADDRESS, NETWORK as SERVICE_NETWORK, NETWORK_PREFIX, is_special};
use crate::api::{
    ApiError, ENDPOINT_SLICES, FieldValidation, Filter, NAMESPACES, NETWORK_POLICIES, PODS, Part,
    PatchType, Registry, Resource, SERVICES, Scope,
};
use crate::controllers::{EventKind, changed_since, host_ports, record};
use crate::files;
use crate::telemetry::Telemetry;

/// Other software can remove the rules, for example when it loads its own ones. Ports of the host can
/// also become free.
const REFRESH: Duration = Duration::from_secs(60);
const SERVICE_LABEL: &str = "kubernetes.io/service-name";
/// Services with one of these labels are not for this proxy.
const FOREIGN_LABELS: [&str; 2] = [
    "service.kubernetes.io/service-proxy-name",
    "service.kubernetes.io/headless",
];
/// Regular users cannot use lower ports of the host. Load balancers get another one instead.
const PORT_OFFSET: u16 = 10_000;
const PORTS_FILE: &str = "service-ports.json";

/// A protocol in lower case and a port.
type PortKey = (String, u16);

/// What the kernel has to know.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Rules {
    /// The table in the language of nft.
    table: String,
    /// Whether the ports of Services must also work at 127.0.0.1.
    localhost: bool,
    /// Where UDP packets to these addresses may go. The kernel remembers flows by itself, even if
    /// their Pod is gone.
    datagrams: Vec<(SocketAddrV4, Vec<SocketAddrV4>)>,
    /// The same for ports of the node.
    datagram_ports: Vec<(u16, Vec<SocketAddrV4>)>,
}

impl Rules {
    /// Give the rules to the kernel. This changes the network namespace of this process.
    pub(super) fn apply(&self, nft: &Path) -> io::Result<()> {
        // Makes the whole network local, so that nothing leaves the host if there is no rule.
        add_loopback_address(API_ADDRESS, NETWORK_PREFIX)?;
        let mut settings = vec!["ip_forward"];
        if self.localhost {
            settings.push("conf/all/route_localnet");
        }
        for setting in settings {
            let path = Path::new("/proc/sys/net/ipv4").join(setting);
            if fs::read_to_string(&path)?.trim() != "1" {
                fs::write(&path, "1")?;
            }
        }
        let mut child = Command::new(nft)
            .args(["-f", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        // The input closes at the end of the statement.
        let written = child
            .stdin
            .take()
            .ok_or(io::ErrorKind::BrokenPipe)?
            .write_all(self.table.as_bytes());
        let output = child.wait_with_output()?;
        if !output.status.success() {
            let message = String::from_utf8_lossy(&output.stderr);
            return Err(io::Error::other(format!("nft: {}", message.trim())));
        }
        written?;
        forget_flows(|flow| self.is_stale(flow)).map(drop)
    }

    /// Whether a UDP flow leads to another place than the present rules.
    fn is_stale(&self, flow: &Flow) -> bool {
        let is_present = |servers: &[SocketAddrV4]| match servers {
            // Nothing translates the address.
            [] => flow.server == flow.target,
            servers => servers.contains(&flow.server),
        };
        let mut addresses = self.datagrams.iter();
        if let Some((_, servers)) = addresses.find(|(address, _)| *address == flow.target) {
            return !is_present(servers);
        }
        let is_translated = flow.server != flow.target;
        if is_service_address(*flow.target.ip()) {
            return is_translated;
        }
        let mut ports = self.datagram_ports.iter();
        match ports.find(|(port, _)| *port == flow.target.port()) {
            // Without a translation, it can be a flow to another host.
            Some((_, servers)) => {
                is_translated && is_pod_address(*flow.server.ip()) && !is_present(servers)
            }
            None => false,
        }
    }
}

fn is_service_address(address: Ipv4Addr) -> bool {
    u32::from(address) >> (32 - NETWORK_PREFIX) == SERVICE_NETWORK >> (32 - NETWORK_PREFIX)
}

pub(super) fn is_pod_address(address: Ipv4Addr) -> bool {
    POD_NETWORK
        .strip_suffix("0/24")
        .is_some_and(|prefix| address.to_string().starts_with(prefix))
}

/// Facts about the node that the rules depend on.
struct View {
    /// The address of the node, which is not present in the namespace of a regular user.
    address: Option<Ipv4Addr>,
    api_port: u16,
    rootless: bool,
    /// Whether the node can be the load balancer of Services.
    load_balancer: bool,
}

/// Whether this proxy is responsible for a Service.
fn is_own(service: &Value) -> bool {
    let labels = at(service, &["metadata", "labels"]);
    !is_deleting(service)
        && at(service, &["spec", "type"]) != "ExternalName"
        && !FOREIGN_LABELS
            .iter()
            .any(|label| !at(labels, &[label]).is_null())
}

/// Whether the node itself is the load balancer of a Service.
fn wants_balancer(service: &Value) -> bool {
    is_own(service)
        && service["spec"]["type"] == "LoadBalancer"
        && at(service, &["spec", "loadBalancerClass"]).is_null()
}

fn uid(object: &Value) -> &str {
    text(object, &["metadata", "uid"])
}

fn number(value: &Value) -> Option<u16> {
    let number = u16::try_from(value.as_u64()?).ok()?;
    (number > 0).then_some(number)
}

/// The key of a port of a Service. `None` if the protocol is unknown.
fn port_key(port: &Value, number: Option<u16>) -> Option<PortKey> {
    let protocol = match text(port, &["protocol"]) {
        "TCP" => "tcp",
        "UDP" => "udp",
        "SCTP" => "sctp",
        _ => return None,
    };
    Some((protocol.to_owned(), number?))
}

/// The ports that a Service has at a load balancer.
fn balancer_ports(service: &Value) -> impl Iterator<Item = PortKey> {
    items(at(service, &["spec", "ports"]))
        .iter()
        .filter_map(|port| port_key(port, number(&port["port"])))
}

/// The ports that a Service has at the node.
fn node_ports(service: &Value) -> impl Iterator<Item = PortKey> {
    items(at(service, &["spec", "ports"]))
        .iter()
        .filter_map(|port| port_key(port, number(&port["nodePort"])))
}

/// Find the endpoints for a port: those that are ready, or otherwise those that still work while they
/// stop.
fn endpoints(service: &Value, port: &Value, slices: &[&Value]) -> BTreeSet<SocketAddrV4> {
    let mut ready = BTreeSet::new();
    let mut stopping = BTreeSet::new();
    for slice in slices {
        let namespace = |object| text(object, &["metadata", "namespace"]);
        if slice["addressType"] != "IPv4" || namespace(slice) != namespace(service) {
            continue;
        }
        let is_same = |other: &&Value| {
            text(other, &["name"]) == text(port, &["name"])
                && (other["protocol"].is_null() || other["protocol"] == port["protocol"])
        };
        let target = items(at(slice, &["ports"])).iter().find(is_same);
        let Some(target) = target.and_then(|port| number(&port["port"])) else {
            continue;
        };
        for endpoint in items(at(slice, &["endpoints"])) {
            let address = endpoint["addresses"][0].as_str();
            let address = address.and_then(|address| address.parse().ok());
            // Nobody can create these, but older versions accepted them.
            let Some(address) = address.filter(|address: &Ipv4Addr| !is_special((*address).into()))
            else {
                continue;
            };
            let address = SocketAddrV4::new(address, target);
            let conditions = at(endpoint, &["conditions"]);
            let is = |key: &str, default| conditions[key].as_bool().unwrap_or(default);
            if is("ready", true) {
                ready.insert(address);
            } else if is("serving", false) && is("terminating", false) {
                stopping.insert(address);
            }
        }
    }
    if ready.is_empty() { stopping } else { ready }
}

/// Translate Services to rules. `balanced` has the UIDs of those with a load balancer on this node, and
/// `policies` the rules for connections of Pods.
fn rules(
    services: &[Value],
    slices: &[Value],
    balanced: &HashSet<String>,
    policies: &str,
    view: &View,
) -> Rules {
    let mut by_service: HashMap<&str, Vec<&Value>> = HashMap::new();
    for slice in slices.iter().filter(|slice| !is_deleting(slice)) {
        let service = text(slice, &["metadata", "labels", SERVICE_LABEL]);
        by_service.entry(service).or_default().push(slice);
    }

    let mut chains = String::new();
    // A key that appears twice would make the whole table invalid.
    let mut addresses: BTreeMap<(Ipv4Addr, PortKey), String> = BTreeMap::new();
    let mut ports: BTreeMap<PortKey, String> = BTreeMap::new();
    let mut hairpins = BTreeSet::new();
    let mut foreign = BTreeSet::new();
    let mut datagrams = BTreeMap::new();
    let mut datagram_ports = BTreeMap::new();
    let mut count = 0;
    for service in services.iter().filter(|service| is_own(service)) {
        let spec = &service["spec"];
        let slices = by_service.get(name(service)).map_or(&[][..], Vec::as_slice);
        let own_address = text(spec, &["clusterIP"]).parse::<Ipv4Addr>().ok();
        let is_balanced = balanced.contains(uid(service));
        let mut others: Vec<Ipv4Addr> = Vec::new();
        others.extend(
            items(at(spec, &["externalIPs"]))
                .iter()
                .filter_map(|address| address.as_str()?.parse::<Ipv4Addr>().ok()),
        );
        // Another load balancer can send packets without a change of their address.
        let mut balancers = Vec::new();
        if spec["type"] == "LoadBalancer" && !is_balanced {
            let ingress = items(at(service, &["status", "loadBalancer", "ingress"])).iter();
            balancers.extend(
                ingress
                    .filter(|ingress| ingress["ipMode"] != "Proxy")
                    .filter_map(|ingress| ingress["ip"].as_str()?.parse::<Ipv4Addr>().ok())
                    .filter(|address| Some(*address) != view.address),
            );
        }
        others.retain(|address| !is_special((*address).into()));
        balancers.retain(|address| !is_special((*address).into()));
        for port in items(at(spec, &["ports"])) {
            let Some(key) = port_key(port, number(&port["port"])) else {
                continue;
            };
            let protocol = key.0.clone();
            let endpoints = endpoints(service, port, slices);
            let list: Vec<_> = endpoints.iter().copied().collect();
            let node_port = number(&port["nodePort"]);
            if protocol == "udp" {
                let targets = own_address.iter().chain(&others).chain(&balancers);
                for address in targets {
                    let address = SocketAddrV4::new(*address, key.1);
                    datagrams.entry(address).or_insert_with(|| list.clone());
                }
                let balancer_port = is_balanced.then_some(key.1);
                for port in node_port.into_iter().chain(balancer_port) {
                    datagram_ports.entry(port).or_insert_with(|| list.clone());
                }
            }
            // Without an endpoint, connections are refused by the last chain.
            if endpoints.is_empty() {
                continue;
            }
            for endpoint in &endpoints {
                if is_pod_address(*endpoint.ip()) {
                    hairpins.insert(*endpoint.ip());
                } else {
                    foreign.insert((*endpoint.ip(), protocol.clone(), endpoint.port()));
                }
            }

            let chain = format!("service_{count}");
            let filtered = format!("balancer_{count}");
            count += 1;
            // The same client always gets the same endpoint, as long as they do not change.
            let choice = if spec["sessionAffinity"] == "ClientIP" {
                "jhash ip saddr"
            } else {
                "numgen random"
            };
            let targets = list.iter().enumerate();
            let targets: Vec<_> = targets
                .map(|(index, address)| format!("{index} : {} . {}", address.ip(), address.port()))
                .collect();
            let _ = writeln!(
                chains,
                "    chain {chain} {{\n        comment \"{}/{}\"\n        meta l4proto {protocol} \
                 dnat ip to {choice} mod {} map {{ {} }}\n    }}",
                text(service, &["metadata", "namespace"]),
                name(service),
                targets.len(),
                targets.join(", "),
            );
            let limits = items(at(spec, &["loadBalancerSourceRanges"]));
            let balancer = if limits.is_empty() {
                &chain
            } else {
                let mut lines = String::new();
                for range in limits.iter().filter_map(|range| network(range.as_str()?)) {
                    let _ = writeln!(lines, "        ip saddr {range} goto {chain}");
                }
                let _ = writeln!(chains, "    chain {filtered} {{\n{lines}    }}");
                &filtered
            };

            for address in own_address.iter().chain(&others) {
                let key = (*address, key.clone());
                addresses.entry(key).or_insert_with(|| chain.clone());
            }
            for address in &balancers {
                let key = (*address, key.clone());
                addresses.entry(key).or_insert_with(|| balancer.clone());
            }
            if let Some(port) = node_port {
                let key = (protocol.clone(), port);
                ports.entry(key).or_insert_with(|| chain.clone());
            }
            if is_balanced {
                ports.entry(key).or_insert_with(|| balancer.clone());
            }
        }
    }

    let addresses = addresses
        .iter()
        .map(|((address, (protocol, port)), chain)| {
            format!("{address} . {protocol} . {port} : goto {chain}")
        });
    let ports = ports
        .iter()
        .map(|((protocol, port), chain)| format!("{protocol} . {port} : goto {chain}"));
    let hairpins = hairpins
        .iter()
        .map(|address| format!("{address} . {address}"));
    let foreign = foreign
        .iter()
        .map(|(address, protocol, port)| format!("{address} . {protocol} . {port}"));
    let sets = [
        set(
            "map addresses",
            "ipv4_addr . inet_proto . inet_service : verdict",
            addresses,
        ),
        set("map ports", "inet_proto . inet_service : verdict", ports),
        set("set hairpins", "ipv4_addr . ipv4_addr", hairpins),
        set(
            "set foreign",
            "ipv4_addr . inet_proto . inet_service",
            foreign,
        ),
    ]
    .concat();
    Rules {
        table: table(&(sets + policies), &chains, view),
        localhost: !view.rootless,
        datagrams: datagrams.into_iter().collect(),
        datagram_ports: datagram_ports.into_iter().collect(),
    }
}

/// Check a range of addresses, and write it in the usual form.
pub(super) fn network(range: &str) -> Option<String> {
    let (address, prefix) = range.trim().split_once('/')?;
    let address: Ipv4Addr = address.parse().ok()?;
    let prefix: u8 = prefix.parse().ok().filter(|prefix| *prefix <= 32)?;
    Some(format!("{address}/{prefix}"))
}

/// Declare a set or a map. An empty list of elements would be a syntax error.
pub(super) fn set(name: &str, kind: &str, elements: impl Iterator<Item = String>) -> String {
    let elements: Vec<_> = elements.collect();
    let mut result = format!("    {name} {{\n        type {kind}\n");
    if !elements.is_empty() {
        let _ = writeln!(result, "        elements = {{ {} }}", elements.join(", "));
    }
    result.push_str("    }\n");
    result
}

fn table(sets: &str, chains: &str, view: &View) -> String {
    let services = format!("{}/{NETWORK_PREFIX}", Ipv4Addr::from(SERVICE_NETWORK));
    let api_port = view.api_port;
    // For a regular user, the address of the node is not in the same namespace as the Pods.
    let node = match view.address {
        Some(address) if view.rootless => {
            format!("        ip daddr {address} meta l4proto . th dport vmap @ports\n")
        }
        _ => String::new(),
    };
    // Replies to 127.0.0.1 only come back with the setting route_localnet, which would also let
    // other hosts reach programs that listen only there. The second chain sees packets after rules of
    // others have changed their address.
    let guard = if view.rootless {
        ""
    } else {
        "    chain guard {
        type filter hook prerouting priority raw
        iifname != \"lo\" ip daddr 127.0.0.0/8 drop
    }
    chain guard-translated {
        type filter hook input priority filter
        iifname != \"lo\" ip daddr 127.0.0.0/8 ct direction original drop
    }
"
    };
    // The first lines remove the previous rules in the same transaction.
    format!(
        "add table ip kubelik
delete table ip kubelik
table ip kubelik {{
{sets}{chains}    chain services {{
        ip daddr . meta l4proto . th dport vmap @addresses
        ip daddr != {services} fib daddr type local meta l4proto . th dport vmap @ports
{node}    }}
    chain prerouting {{
        type nat hook prerouting priority dstnat
        jump services
    }}
    chain output {{
        type nat hook output priority dstnat
        jump services
    }}
    chain postrouting {{
        type nat hook postrouting priority srcnat
        oifname \"lo\" return
        ct status dnat ip saddr . ip daddr @hairpins masquerade
        ct status dnat ip saddr 127.0.0.0/8 masquerade
        ct status dnat ip daddr . meta l4proto . th dport @foreign masquerade
        ip saddr {POD_NETWORK} ip daddr != {{ {POD_NETWORK}, 224.0.0.0/4 }} masquerade
    }}
    chain input {{
        type filter hook input priority filter
        ct direction reply return
        ip daddr {API_ADDRESS} tcp dport {api_port} return
        ip daddr {services} meta l4proto tcp reject with tcp reset
        ip daddr {services} meta l4proto {{ udp, sctp }} reject
    }}
{guard}}}
"
    )
}

/// The state of the cluster that the proxy looks at.
struct Snapshot {
    services: Vec<Value>,
    slices: Vec<Value>,
    /// Ports that Pods use at the address of the host.
    pod_ports: HashSet<PortKey>,
    /// Empty without NetworkPolicies.
    connections: policy::Objects,
}

impl Snapshot {
    fn load(registry: &Registry, node_name: &str) -> Result<Self, ApiError> {
        let list = |resource: &'static Resource, fields: &str| {
            let scope = Scope {
                resource,
                namespace: None,
            };
            let filter = Filter::parse(resource, "", fields)?;
            Ok::<_, ApiError>(registry.list(&scope, &filter)?.0)
        };
        let pods = list(&PODS, &format!("spec.nodeName={node_name}"))?;
        let policies = list(&NETWORK_POLICIES, "")?;
        let is_finished =
            |pod: &&Value| ["Succeeded", "Failed"].contains(&text(pod, &["status", "phase"]));
        let pod_ports = pods
            .iter()
            .filter(|pod| !is_finished(pod))
            .flat_map(host_ports)
            .filter_map(|port| {
                Some((
                    port.protocol.to_lowercase(),
                    u16::try_from(port.number).ok()?,
                ))
            })
            .collect();
        let mut services = list(&SERVICES, "")?;
        // Older Services keep their ports if others want the same.
        services.sort_by_cached_key(|service| {
            let created = text(service, &["metadata", "creationTimestamp"]).to_owned();
            (created, uid(service).to_owned())
        });
        Ok(Self {
            services,
            slices: list(&ENDPOINT_SLICES, "")?,
            pod_ports,
            connections: if policies.is_empty() {
                policy::Objects::default()
            } else {
                policy::Objects {
                    policies,
                    pods,
                    namespaces: list(&NAMESPACES, "")?,
                }
            },
        })
    }
}

/// Find the ports of this host where programs listen.
fn listening_ports() -> HashSet<PortKey> {
    let mut ports = HashSet::new();
    for (protocol, file, state) in [
        ("tcp", "tcp", "0A"),
        ("tcp", "tcp6", "0A"),
        ("udp", "udp", "07"),
        ("udp", "udp6", "07"),
    ] {
        let table = fs::read_to_string(format!("/proc/net/{file}")).unwrap_or_default();
        let found = parse_ports(&table, state);
        ports.extend(found.map(|port| (protocol.to_owned(), port)));
    }
    ports
}

/// Read the ports of sockets with a certain state from a table in `/proc/net`.
fn parse_ports<'a>(table: &'a str, state: &'a str) -> impl Iterator<Item = u16> + 'a {
    table.lines().skip(1).filter_map(move |line| {
        let mut fields = line.split_whitespace().skip(1);
        let (_, port) = fields.next()?.rsplit_once(':')?;
        let port = u16::from_str_radix(port, 16).ok()?;
        (fields.nth(1)? == state).then_some(port)
    })
}

/// The lowest port of the host that this user can use.
fn first_port() -> u16 {
    let path = "/proc/sys/net/ipv4/ip_unprivileged_port_start";
    let start = fs::read_to_string(path).ok();
    let start = start.and_then(|start| start.trim().parse().ok());
    start.unwrap_or(1024)
}

pub(super) struct Proxy {
    registry: Arc<Registry>,
    runtime: Runtime,
    node_name: String,
    view: View,
    telemetry: Arc<Telemetry>,
    address: watch::Receiver<IpAddr>,
    /// Receives sockets for the address of the API in the Service network. `None` if the server
    /// already listens there.
    listeners: Option<mpsc::Sender<TcpListener>>,
    is_listening: bool,
    applied: Option<Rules>,
    /// Ports of the host that lead to the namespace of a regular user. `None` if unknown.
    opened: Option<Vec<Port>>,
    /// Why Services have no load balancer, by UID. Avoids repeating the same event.
    problems: HashMap<String, String>,
    /// Whether the status of all Services was compared with the ports of this node.
    is_reported: bool,
    /// Whether changes of Pods matter.
    has_policies: bool,
    /// Whether the firewall has the rules for all changes that were looked at.
    is_applied: bool,
}

impl Proxy {
    pub(super) fn new(
        registry: Arc<Registry>,
        runtime: Runtime,
        settings: &Settings,
        listeners: mpsc::Sender<TcpListener>,
    ) -> Self {
        let rootless = runtime.namespace.is_some();
        let is_everywhere = settings.address.is_unspecified() && !rootless;
        Self {
            address: runtime.address.subscribe(),
            telemetry: settings.telemetry.clone(),
            registry,
            runtime,
            node_name: settings.node_name.clone(),
            view: View {
                address: None,
                api_port: settings.api_port,
                rootless,
                load_balancer: settings.load_balancer,
            },
            listeners: (!is_everywhere).then_some(listeners),
            is_listening: false,
            applied: None,
            opened: None,
            problems: HashMap::new(),
            is_reported: false,
            has_policies: false,
            is_applied: false,
        }
    }

    /// Follow the changes of Services until the task ends.
    pub(super) async fn run(mut self) {
        let mut revisions = self.registry.store().revisions();
        let mut last_error = String::new();
        loop {
            let mut position = *revisions.borrow_and_update();
            let mut wake = Instant::now() + REFRESH;
            let result = self.update().await.map_err(|error| error.to_string());
            self.telemetry.report("network", result.clone());
            match result {
                Ok(()) => last_error.clear(),
                Err(error) => {
                    if error != last_error {
                        warn!("cannot update the network of services: {error}");
                        last_error = error;
                    }
                    wake = Instant::now() + RETRY;
                }
            }
            loop {
                let is_relevant = tokio::select! {
                    changed = revisions.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        let registry = self.registry.clone();
                        let resources = [
                            &NETWORK_POLICIES, &SERVICES, &ENDPOINT_SLICES, &NAMESPACES, &PODS,
                        ];
                        let count = if self.has_policies { 5 } else { 3 };
                        let check =
                            move || changed_since(&registry, &resources[..count], position);
                        match tokio::task::spawn_blocking(check).await {
                            Ok(Ok((is_relevant, current))) => {
                                position = current;
                                if !is_relevant && self.is_applied {
                                    self.runtime.protected.send_replace(position);
                                }
                                is_relevant
                            }
                            // The history was compacted.
                            _ => true,
                        }
                    }
                    () = sleep_until(wake) => {
                        self.applied = None;
                        true
                    }
                    // The sender exists as long as the runtime.
                    Ok(()) = self.address.changed() => true,
                    () = self.runtime.replaced.notified() => {
                        // Everything was in the previous namespaces.
                        self.applied = None;
                        self.opened = None;
                        self.is_listening = false;
                        true
                    }
                };
                if is_relevant {
                    break;
                }
            }
        }
    }

    /// Make the network match the Services.
    pub(super) async fn update(&mut self) -> Result<(), Error> {
        self.view.address = match *self.address.borrow_and_update() {
            IpAddr::V4(address) => Some(address),
            IpAddr::V6(_) => None,
        };
        self.is_applied = false;
        let (registry, name) = (self.registry.clone(), self.node_name.clone());
        let load = move || {
            // The snapshot can be newer, but never older.
            let revision = registry.store().revision();
            Ok((revision, Snapshot::load(&registry, &name)?))
        };
        let (revision, snapshot) = blocking(load).await?;
        self.has_policies = !snapshot.connections.policies.is_empty();
        let mut problems = self.find_conflicts(&snapshot);
        // Rules come first, because the port of the API must not depend on ports of the host.
        self.apply(&snapshot, &problems).await?;
        // Pods do not have to wait for the rest, which can fail for other reasons.
        self.is_applied = true;
        self.runtime.protected.send_replace(revision);
        self.listen().await?;
        let failures = self.open_ports(&snapshot, &mut problems).await?;
        if failures {
            self.apply(&snapshot, &problems).await?;
        }
        self.report(snapshot, problems).await
    }

    /// Find Services whose load balancer cannot work, with the reason, by UID.
    fn find_conflicts(&self, snapshot: &Snapshot) -> HashMap<String, String> {
        let mut problems = HashMap::new();
        let services = snapshot.services.iter();
        let services: Vec<_> = services.filter(|service| self.is_wanted(service)).collect();
        if services.is_empty() {
            return problems;
        }
        // In the other case, the attempt to open the port shows whether it is free.
        let used = if self.view.rootless {
            HashSet::new()
        } else {
            listening_ports()
        };
        let mut claimed = HashSet::from([("tcp".to_owned(), self.view.api_port)]);
        // Services that have their ports keep them.
        let (present, new): (Vec<_>, Vec<_>) = services
            .into_iter()
            .partition(|service| self.has_status(service));
        for (service, is_new) in present
            .into_iter()
            .map(|service| (service, false))
            .chain(new.into_iter().map(|service| (service, true)))
        {
            let ports: Vec<_> = balancer_ports(service).collect();
            let conflict = ports.iter().find_map(|port| {
                let user = if claimed.contains(port) {
                    "another service or the API"
                } else if is_new && snapshot.pod_ports.contains(port) {
                    "a pod"
                } else if is_new && used.contains(port) {
                    "a program on the host"
                } else {
                    return None;
                };
                Some(format!("port {}/{} is in use by {user}", port.1, port.0))
            });
            match conflict {
                Some(conflict) => {
                    problems.insert(uid(service).to_owned(), conflict);
                }
                None => claimed.extend(ports),
            }
        }
        problems
    }

    /// Whether the node should be the load balancer of a Service.
    fn is_wanted(&self, service: &Value) -> bool {
        self.view.load_balancer && wants_balancer(service)
    }

    /// Whether the status of a Service has this node as the load balancer, maybe with an earlier
    /// address.
    fn has_status(&self, service: &Value) -> bool {
        let address = self.address.borrow().to_string();
        is_balanced_by(service, &address)
            // Nobody else is responsible for these Services.
            || self.view.load_balancer && !balancer_addresses(service).is_empty()
    }

    async fn apply(
        &mut self,
        snapshot: &Snapshot,
        problems: &HashMap<String, String>,
    ) -> Result<(), Error> {
        let balanced = snapshot
            .services
            .iter()
            .filter(|service| self.is_wanted(service) && !problems.contains_key(uid(service)))
            .map(|service| uid(service).to_owned())
            .collect();
        let rules = rules(
            &snapshot.services,
            &snapshot.slices,
            &balanced,
            &policy::rules(&snapshot.connections),
            &self.view,
        );
        if self.applied.as_ref() == Some(&rules) {
            return Ok(());
        }
        let (runtime, new) = (self.runtime.clone(), rules.clone());
        let nft = runtime.program("nft");
        tokio::task::spawn_blocking(move || match &runtime.namespace {
            Some(namespace) => namespace.apply_rules(&nft, &new),
            None => new.apply(&nft),
        })
        .await??;
        self.applied = Some(rules);
        Ok(())
    }

    /// Listen at the address of the API for Pods.
    async fn listen(&mut self) -> Result<(), Error> {
        let Some(listeners) = &self.listeners else {
            return Ok(());
        };
        if self.is_listening {
            return Ok(());
        }
        let address = SocketAddr::from((API_ADDRESS, self.view.api_port));
        let listener = match self.runtime.namespace.clone() {
            Some(namespace) => {
                let listener =
                    tokio::task::spawn_blocking(move || namespace.listen(address)).await??;
                listener.set_nonblocking(true)?;
                TcpListener::from_std(listener)?
            }
            None => TcpListener::bind(address).await?,
        };
        listeners.send(listener).await?;
        self.is_listening = true;
        Ok(())
    }

    /// Lead ports of the host to the namespace of a regular user. Adds Services whose load balancer
    /// cannot get its ports to `problems`, and returns whether there are any.
    async fn open_ports(
        &mut self,
        snapshot: &Snapshot,
        problems: &mut HashMap<String, String>,
    ) -> Result<bool, Error> {
        let Some(namespace) = self.runtime.namespace.clone() else {
            return Ok(false);
        };
        let file = self.runtime.state.join(PORTS_FILE);
        let mut opened = if let Some(opened) = self.opened.take() {
            opened
        } else {
            // An earlier server can have opened some of them.
            let known: Vec<Port> = fs::read(&file)
                .ok()
                .and_then(|contents| serde_json::from_slice(&contents).ok())
                .unwrap_or_default();
            namespace.present_ports(known).await?
        };
        let before = opened.clone();
        let first_port = first_port();
        let mut wanted = Vec::new();
        for service in snapshot.services.iter().filter(|service| is_own(service)) {
            wanted.extend(node_ports(service).map(|key| (forward(&key, key.1), None)));
            if self.is_wanted(service) && !problems.contains_key(uid(service)) {
                wanted.extend(balancer_ports(service).map(|key| {
                    let number = host_port(key.1, first_port);
                    (forward(&key, number), Some(service))
                }));
            }
        }
        let mut unused = opened.clone();
        unused.retain(|port| !wanted.iter().any(|(wanted, _)| wanted == port));
        if !unused.is_empty() {
            namespace.close_ports(&unused).await?;
            opened.retain(|port| !unused.contains(port));
        }
        let mut has_failures = false;
        for (port, balanced) in wanted {
            // SCTP is only possible inside of the cluster.
            if opened.contains(&port) || port.protocol == "sctp" {
                continue;
            }
            match namespace.open_port(&port).await {
                Ok(()) => opened.push(port),
                Err(error) => {
                    if let Some(service) = balanced {
                        problems.insert(uid(service).to_owned(), error.to_string());
                        has_failures = true;
                    } else {
                        warn!("{error}");
                    }
                }
            }
        }
        if opened != before {
            files::write_atomically(&file, &serde_json::to_vec(&opened)?, 0o600)?;
        }
        self.opened = Some(opened);
        Ok(has_failures)
    }

    /// Show in the status of Services whether this node is their load balancer.
    async fn report(
        &mut self,
        snapshot: Snapshot,
        problems: HashMap<String, String>,
    ) -> Result<(), Error> {
        // Another program is responsible, after the first update removed what is left from before.
        if !self.view.load_balancer && self.is_reported {
            return Ok(());
        }
        let mut changes = Vec::new();
        for service in snapshot.services {
            let problem = problems.get(uid(&service));
            let address = self.address.borrow().to_string();
            let is_wanted = self.is_wanted(&service) && problem.is_none();
            let is_new_problem = problem.is_some() && self.problems.get(uid(&service)) != problem;
            // A class means that somebody else writes the status.
            let is_foreign = !at(&service, &["spec", "loadBalancerClass"]).is_null();
            let is_outdated = if is_wanted {
                !is_balanced_by(&service, &address)
            } else {
                self.has_status(&service)
            };
            if is_outdated && !is_foreign || is_new_problem {
                changes.push((service, is_wanted, is_new_problem));
            }
        }
        let (registry, address) = (self.registry.clone(), *self.address.borrow());
        let moved = self.view.rootless.then(first_port);
        let messages = problems.clone();
        blocking(move || {
            for (service, is_wanted, is_new_problem) in changes {
                write_status(&registry, &service, is_wanted.then_some(address))?;
                if is_new_problem && let Some(problem) = messages.get(uid(&service)) {
                    let message = format!("the load balancer has to wait: {problem}");
                    let kind = EventKind::Warning;
                    record(&registry, &service, "kubelik", kind, "PortInUse", &message);
                }
                let Some(first_port) = moved.filter(|_| is_wanted) else {
                    continue;
                };
                for (_, port) in balancer_ports(&service) {
                    let used = host_port(port, first_port);
                    if used != port {
                        let message = format!(
                            "port {port} is available as port {used} of the host, because a \
                             regular user cannot use ports below {first_port}"
                        );
                        info!("{}: {message}", name(&service));
                        let kind = EventKind::Normal;
                        record(
                            &registry,
                            &service,
                            "kubelik",
                            kind,
                            "PortChanged",
                            &message,
                        );
                    }
                }
            }
            Ok(())
        })
        .await?;
        self.problems = problems;
        self.is_reported = true;
        Ok(())
    }
}

fn balancer_addresses(service: &Value) -> &[Value] {
    items(at(service, &["status", "loadBalancer", "ingress"]))
}

fn is_balanced_by(service: &Value, address: &str) -> bool {
    matches!(balancer_addresses(service), [ingress] if ingress["ip"] == address)
}

/// The port of the host for a port of a load balancer.
fn host_port(port: u16, first_port: u16) -> u16 {
    if port < first_port {
        port.saturating_add(PORT_OFFSET)
    } else {
        port
    }
}

/// Lead a port of the host to a port in the namespace of a regular user.
fn forward((protocol, target): &PortKey, number: u16) -> Port {
    Port {
        protocol: protocol.clone(),
        address: Ipv4Addr::UNSPECIFIED.to_string(),
        number: number.into(),
        target: (number != *target).then(|| (*target).into()),
    }
}

fn write_status(
    registry: &Registry,
    service: &Value,
    address: Option<IpAddr>,
) -> Result<(), ApiError> {
    let ingress = address.map(|address| json!([{"ip": address.to_string(), "ipMode": "VIP"}]));
    let patch = json!({
        "metadata": {"uid": uid(service)},
        "status": {"loadBalancer": {"ingress": ingress}},
    });
    let scope = Scope {
        resource: &SERVICES,
        namespace: Some(text(service, &["metadata", "namespace"]).to_owned()),
    };
    let result = registry.patch(
        &scope,
        name(service),
        Part::Status,
        PatchType::Merge,
        &patch,
        FieldValidation::Ignore,
    );
    match result {
        // It was deleted or replaced, which causes another update.
        Err(error) if ![404, 409].contains(&error.code) => Err(error),
        _ => Ok(()),
    }
}

/// Undo the changes to the host that are not in the table.
pub(super) fn remove_settings() -> io::Result<()> {
    // The guard against connections from other hosts is gone.
    fs::write("/proc/sys/net/ipv4/conf/all/route_localnet", "0")?;
    let address = format!("{API_ADDRESS}/{NETWORK_PREFIX}");
    let output = Command::new("ip")
        .args(["address", "delete", &address, "dev", "lo"])
        .stdin(Stdio::null())
        .output()?;
    let message = String::from_utf8_lossy(&output.stderr);
    // It is missing if the network never worked.
    if output.status.success() || message.contains("Cannot assign") || message.contains("not found")
    {
        return Ok(());
    }
    Err(io::Error::other(format!("ip: {}", message.trim())))
}

/// Read rules from a file, which the server writes for the process in the other namespaces.
pub(super) fn read(file: &Path) -> io::Result<Rules> {
    Ok(serde_json::from_slice(&fs::read(file)?)?)
}

/// Ask nft whether it understands a table. Skipped if the payload is not part of the build.
#[cfg(test)]
fn check(table: &str) {
    let Some(payload) = crate::agent::payload::embedded() else {
        return;
    };
    // The other programs would only take time.
    let directory = tempfile::tempdir().expect("create temp directory");
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(payload.archive));
    let mut entries = archive
        .entries()
        .expect("read")
        .map(|entry| entry.expect("entry"));
    let is_nft = |entry: &tar::Entry<_>| entry.path().is_ok_and(|path| path.ends_with("nft"));
    let mut nft = entries.find(is_nft).expect("nft");
    nft.unpack(directory.path().join("nft")).expect("unpack");
    let file = directory.path().join("rules.nft");
    fs::write(&file, table).expect("write");
    let output = Command::new("unshare")
        .args(["--user", "--map-root-user", "--net"])
        .arg(directory.path().join("nft"))
        .args(["--check", "--file"])
        .arg(&file)
        .output()
        .expect("run nft");
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{message}\n{}", table);
}

/// Like [`check`], for the parts that the rules for connections consist of.
#[cfg(test)]
pub(super) fn check_table(parts: &str) {
    check(&format!("table ip kubelik {{\n{parts}}}\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIEW: View = View {
        address: Some(Ipv4Addr::new(192, 168, 1, 5)),
        api_port: 6443,
        rootless: false,
        load_balancer: true,
    };

    fn service(name: &str, spec: Value) -> Value {
        json!({
            "metadata": {"name": name, "namespace": "default", "uid": name},
            "spec": spec,
        })
    }

    fn slice(service: &str, port: &Value, endpoints: &Value) -> Value {
        json!({
            "metadata": {"namespace": "default", "labels": {SERVICE_LABEL: service}},
            "addressType": "IPv4",
            "ports": [port],
            "endpoints": endpoints,
        })
    }

    fn endpoint(address: &str) -> Value {
        json!({"addresses": [address], "conditions": {"ready": true}})
    }

    fn address(text: &str) -> SocketAddrV4 {
        text.parse().expect("address")
    }

    #[test]
    fn services_become_rules() {
        let web = service(
            "web",
            json!({
                "type": "LoadBalancer",
                "clusterIP": "10.43.1.1",
                "externalIPs": ["192.0.2.1"],
                "loadBalancerSourceRanges": ["192.168.0.0/16", "nonsense"],
                "ports": [{"name": "http", "protocol": "TCP", "port": 80, "nodePort": 30080}],
            }),
        );
        let dns = service(
            "dns",
            json!({
                "type": "ClusterIP",
                "clusterIP": "10.43.0.10",
                "sessionAffinity": "ClientIP",
                "ports": [{"protocol": "UDP", "port": 53}],
            }),
        );
        let empty = service(
            "empty",
            json!({
                "type": "ClusterIP",
                "clusterIP": "10.43.1.2",
                "ports": [{"protocol": "UDP", "port": 53}],
            }),
        );
        let slices = [
            slice(
                "web",
                &json!({"name": "http", "protocol": "TCP", "port": 8080}),
                &json!([endpoint("10.42.0.6"), endpoint("10.42.0.5")]),
            ),
            slice(
                "dns",
                &json!({"name": "", "protocol": "UDP", "port": 53}),
                &json!([endpoint("198.51.100.1")]),
            ),
        ];
        let balanced = HashSet::from(["web".to_owned()]);
        let rules = rules(&[web, dns, empty], &slices, &balanced, "", &VIEW);
        for part in [
            "10.43.1.1 . tcp . 80 : goto service_0",
            "192.0.2.1 . tcp . 80 : goto service_0",
            "tcp . 30080 : goto service_0",
            "tcp . 80 : goto balancer_0",
            "ip saddr 192.168.0.0/16 goto service_0",
            "numgen random mod 2 map { 0 : 10.42.0.5 . 8080, 1 : 10.42.0.6 . 8080 }",
            "10.43.0.10 . udp . 53 : goto service_1",
            "jhash ip saddr mod 1 map { 0 : 198.51.100.1 . 53 }",
            "elements = { 10.42.0.5 . 10.42.0.5, 10.42.0.6 . 10.42.0.6 }",
            "elements = { 198.51.100.1 . udp . 53 }",
        ] {
            assert!(rules.table.contains(part), "{part}\n{}", rules.table);
        }
        assert!(!rules.table.contains("10.43.1.2"));
        assert!(rules.localhost);
        check(&rules.table);

        let flow = |target: &str, server: &str| Flow {
            target: address(target),
            server: address(server),
        };
        for (flow, is_stale) in [
            (flow("10.43.0.10:53", "198.51.100.1:53"), false),
            (flow("10.43.0.10:53", "10.42.0.9:53"), true),
            // The Service had no endpoints when the flow started.
            (flow("10.43.0.10:53", "10.43.0.10:53"), true),
            (flow("10.43.1.2:53", "10.43.1.2:53"), false),
            (flow("10.43.1.2:53", "10.42.0.9:53"), true),
            (flow("10.43.1.9:53", "10.42.0.9:53"), true),
            (flow("192.0.2.7:53", "192.0.2.7:53"), false),
        ] {
            assert_eq!(rules.is_stale(&flow), is_stale, "{flow:?}");
        }
    }

    #[test]
    fn a_cluster_without_services_has_valid_rules() {
        for rootless in [false, true] {
            let view = View { rootless, ..VIEW };
            let rules = rules(&[], &[], &HashSet::new(), "", &view);
            assert_eq!(rules.table.contains("chain guard"), !rootless);
            assert_eq!(rules.table.contains("192.168.1.5"), rootless);
            check(&rules.table);
        }
    }

    #[test]
    fn duplicates_do_not_break_the_rules() {
        let spec = json!({
            "type": "ClusterIP",
            "clusterIP": "10.43.1.1",
            "externalIPs": ["192.0.2.1", "192.0.2.1", "127.0.0.1"],
            "ports": [{"protocol": "TCP", "port": 80}],
        });
        let port = json!({"protocol": "TCP", "port": 80});
        let endpoints = json!([endpoint("10.42.0.5"), endpoint("10.42.0.5"), endpoint("x")]);
        let slices = [slice("a", &port, &endpoints), slice("b", &port, &endpoints)];
        let services = [service("a", spec.clone()), service("b", spec)];
        let rules = rules(&services, &slices, &HashSet::new(), "", &VIEW);
        assert_eq!(rules.table.matches("192.0.2.1 . tcp").count(), 1);
        assert!(!rules.table.contains("127.0.0.1 . tcp"));
        assert!(rules.table.contains("mod 1 map"));
        check(&rules.table);
    }

    #[test]
    fn stopping_endpoints_are_the_last_choice() {
        let port = json!({"name": "http", "protocol": "TCP", "port": 80});
        let service = service("web", json!({"ports": [port]}));
        let stopping = json!({
            "addresses": ["10.42.0.7"],
            "conditions": {"ready": false, "serving": true, "terminating": true},
        });
        let failing = json!({
            "addresses": ["10.42.0.8"],
            "conditions": {"ready": false, "serving": false, "terminating": false},
        });
        let find = |list: Value| {
            let slice = slice("web", &json!({"name": "http", "port": 8080}), &list);
            let found = endpoints(&service, &port, &[&slice]);
            found.iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        let all = json!([endpoint("10.42.0.5"), stopping, failing]);
        assert_eq!(find(all), ["10.42.0.5:8080"]);
        assert_eq!(find(json!([stopping, failing])), ["10.42.0.7:8080"]);
        assert!(find(json!([failing])).is_empty());
    }

    #[test]
    fn services_of_other_proxies_are_ignored() {
        let mut service = service("web", json!({"type": "LoadBalancer"}));
        assert!(wants_balancer(&service));
        service["spec"]["loadBalancerClass"] = "example.com/other".into();
        assert!(is_own(&service) && !wants_balancer(&service));
        service["metadata"]["labels"] = json!({"service.kubernetes.io/headless": ""});
        assert!(!is_own(&service));
    }

    #[test]
    fn an_earlier_address_is_outdated() {
        let mut service = service("web", json!({"type": "LoadBalancer"}));
        assert!(!is_balanced_by(&service, "192.0.2.1"));
        service["status"]["loadBalancer"]["ingress"] = json!([{"ip": "192.0.2.1"}]);
        assert!(is_balanced_by(&service, "192.0.2.1"));
        assert!(!is_balanced_by(&service, "192.0.2.2"));
        assert_eq!(balancer_addresses(&service).len(), 1);
    }

    #[test]
    fn listening_sockets_are_found() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue\n   \
                     0: 0100007F:1F90 00000000:0000 0A 00000000:00000000\n   \
                     1: 0100007F:1F91 0100007F:1F90 01 00000000:00000000\n";
        assert_eq!(parse_ports(table, "0A").collect::<Vec<_>>(), [8080]);
    }

    #[test]
    fn ports_of_the_system_move() {
        assert_eq!(host_port(80, 1024), 10_080);
        assert_eq!(host_port(8080, 1024), 8080);
        assert_eq!(host_port(80, 80), 80);
        let port = forward(&("tcp".to_owned(), 80), 10_080);
        assert_eq!((port.number, port.target), (10_080, Some(80)));
        assert_eq!(forward(&("tcp".to_owned(), 8080), 8080).target, None);
        assert_eq!(network("10.0.0.0/8"), Some("10.0.0.0/8".to_owned()));
        assert_eq!(network("10.0.0.0/33"), None);
        assert_eq!(network("::/0"), None);
    }

    #[test]
    fn addresses_belong_to_their_networks() {
        assert!(is_service_address(API_ADDRESS));
        assert!(!is_service_address(Ipv4Addr::new(10, 42, 0, 1)));
        assert!(is_pod_address(Ipv4Addr::new(10, 42, 0, 1)));
        assert!(!is_pod_address(Ipv4Addr::new(10, 42, 1, 1)));
    }
}
