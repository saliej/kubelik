//! Translates Pods for the container runtime.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;

use super::cri::v1::{self, NamespaceMode, Protocol};
use super::cri::{CONTAINER_NAME, POD_NAME, POD_NAMESPACE, POD_UID};
use super::namespace::{self, Namespace, Port};
use super::sub_path;
use super::volumes::{self, Objects};
use crate::api::configuration::entries;
use crate::api::document::{at, items, name, text};
use crate::api::service::API_ADDRESS;
use crate::api::{CONFIG_MAPS, SECRETS, check_sub_path, quantity};
use crate::auth::Issuer;
use crate::controllers::{is_everywhere, short_hash};
use crate::files::SUB_PATHS;
use crate::tree;

/// Paths that show information about the host.
const MASKED_PATHS: [&str; 12] = [
    "/proc/asound",
    "/proc/acpi",
    "/proc/interrupts",
    "/proc/kcore",
    "/proc/keys",
    "/proc/latency_stats",
    "/proc/timer_list",
    "/proc/timer_stats",
    "/proc/sched_debug",
    "/proc/scsi",
    "/sys/devices/virtual/powercap",
    "/sys/firmware",
];
const READONLY_PATHS: [&str; 5] = [
    "/proc/bus",
    "/proc/fs",
    "/proc/irq",
    "/proc/sys",
    "/proc/sysrq-trigger",
];
const CPU_PERIOD: f64 = 100_000.0;

/// What the translation needs to know besides the Pod.
pub(super) struct Context<'a> {
    pub(super) pod: &'a Value,
    /// Files of this Pod: logs, volumes, and `/etc/hosts`.
    pub(super) directory: PathBuf,
    pub(super) host_address: String,
    /// Empty until the sandbox exists.
    pub(super) pod_address: String,
    /// The resources of the node.
    pub(super) capacity: &'a Value,
    pub(super) systemd: bool,
    /// The contents of `resolv.conf` on the host.
    pub(super) resolver: String,
    pub(super) namespace: Option<&'a Namespace>,
    pub(super) objects: Objects,
    pub(super) network: Network,
    pub(super) tokens: Arc<Issuer>,
}

/// What a Pod has to know about Services.
#[derive(Default)]
pub(super) struct Network {
    /// Those that the Pod finds in its environment.
    services: Vec<Value>,
    /// The address of the DNS server of the cluster. `None` if there is none.
    dns_server: Option<String>,
}

impl Network {
    pub(super) fn new(pod: &Value, services: Vec<Value>) -> Self {
        let is_dns = |service: &&Value| {
            name(service) == DNS_SERVICE
                && text(service, &["metadata", "namespace"]) == "kube-system"
        };
        let address = |service: &Value| text(service, &["spec", "clusterIP"]).to_owned();
        let dns_server = services.iter().find(is_dns).map(address);
        Self {
            dns_server: dns_server.filter(|address| !["", "None"].contains(&address.as_str())),
            services: visible_services(pod, services),
        }
    }
}

impl Context<'_> {
    /// Change the group of a directory and everything in it.
    pub(super) fn give(&self, directory: &Path, group: u32) -> io::Result<()> {
        match self.namespace {
            Some(namespace) => namespace.give(directory, group),
            None => namespace::give(directory, group),
        }
    }
}

pub(super) fn uid(pod: &Value) -> &str {
    text(pod, &["metadata", "uid"])
}

fn hostname(pod: &Value) -> &str {
    match text(pod, &["spec", "hostname"]) {
        "" => name(pod),
        hostname => hostname,
    }
}

/// The name of a Pod in the DNS of the cluster. `None` if it has none, which is normal.
fn full_name(pod: &Value) -> Option<String> {
    let subdomain = text(pod, &["spec", "subdomain"]);
    let namespace = text(pod, &["metadata", "namespace"]);
    let hostname = hostname(pod);
    (!subdomain.is_empty())
        .then(|| format!("{hostname}.{subdomain}.{namespace}.svc.{CLUSTER_DOMAIN}"))
}

pub(super) fn uses_host_network(pod: &Value) -> bool {
    at(pod, &["spec", "hostNetwork"]) == true
}

const CLUSTER_DOMAIN: &str = "cluster.local";
/// The Service of the DNS server, in the namespace `kube-system`. Programs expect this name.
const DNS_SERVICE: &str = "kube-dns";

/// Get the ports of the host that a sandbox uses, which have to lead to the namespace of a regular
/// user. All requests arrive at the same address there. Several Pods can use one port at different
/// addresses of the host, so such ports lead to another one of the namespace that is not in `used`.
pub(super) fn take_host_ports(
    config: &mut v1::PodSandboxConfig,
    mut used: HashSet<i32>,
) -> Vec<Port> {
    let mut ports = Vec::new();
    let mut moved = Vec::new();
    for mapping in &mut config.port_mappings {
        let is_everywhere = is_everywhere(&mapping.host_ip);
        let mut port = Port {
            protocol: match mapping.protocol() {
                Protocol::Tcp => "tcp".to_owned(),
                Protocol::Udp => "udp".to_owned(),
                Protocol::Sctp => "sctp".to_owned(),
            },
            address: match std::mem::take(&mut mapping.host_ip) {
                _ if is_everywhere => "0.0.0.0".to_owned(),
                address => address,
            },
            number: mapping.host_port,
            target: None,
        };
        if !is_everywhere {
            // Pods in the namespace can use the port at its address without the detour.
            mapping.host_ip.clone_from(&port.address);
            let target = moved_port(&port.address, port.number, &used);
            used.insert(target);
            port.target = Some(target);
            moved.push(v1::PortMapping {
                host_port: target,
                host_ip: String::new(),
                ..mapping.clone()
            });
        }
        ports.push(port);
    }
    config.port_mappings.extend(moved);
    ports
}

/// Select a port that neither Services nor outgoing connections use, and no other Pod.
fn moved_port(address: &str, number: i32, used: &HashSet<i32>) -> i32 {
    const FIRST: i32 = 61_000;
    const COUNT: i32 = u16::MAX as i32 - FIRST;
    let hash = short_hash(&format!("{address}:{number}"));
    let hash = i32::from_str_radix(&hash[..6], 16).unwrap_or_default();
    let mut ports = (0..COUNT).map(|step| FIRST + (hash + step) % COUNT);
    ports.find(|port| !used.contains(port)).unwrap_or(FIRST)
}

/// Select the Services that a Pod finds in its environment: those of its namespace, unless it does
/// not want them, and always the one of the API.
fn visible_services(pod: &Value, services: Vec<Value>) -> Vec<Value> {
    let pod_namespace = text(pod, &["metadata", "namespace"]);
    let has_links = at(pod, &["spec", "enableServiceLinks"]) != false;
    let is_own =
        |service: &Value| has_links && text(service, &["metadata", "namespace"]) == pod_namespace;
    let mut services = services;
    services.retain(|service| {
        let is_api =
            text(service, &["metadata", "namespace"]) == "default" && name(service) == "kubernetes";
        let address = text(service, &["spec", "clusterIP"]);
        !["", "None"].contains(&address) && (is_own(service) || is_api)
    });
    // A Service of the namespace hides the one of the API with the same name.
    if services
        .iter()
        .any(|service| is_own(service) && name(service) == "kubernetes")
    {
        services.retain(|service| is_own(service));
    }
    services
}

pub(super) fn sandbox(context: &Context, attempt: u32) -> v1::PodSandboxConfig {
    let pod = context.pod;
    let spec = at(pod, &["spec"]);
    let namespace = text(pod, &["metadata", "namespace"]);
    let mut hostname = hostname(pod);
    let full_name = full_name(pod);
    if let Some(name) = full_name.as_deref()
        && at(spec, &["setHostnameAsFQDN"]) == true
    {
        hostname = name;
    }
    // Linux allows 64 characters, Kubernetes 63.
    let hostname: String = hostname.chars().take(63).collect();
    let hostname = hostname.trim_end_matches(['-', '.']).to_owned();
    let security = &spec["securityContext"];
    let ports = items(&spec["containers"])
        .iter()
        .flat_map(|container| items(&container["ports"]))
        .filter(|port| port["hostPort"].as_i64().is_some_and(|port| port > 0))
        .map(|port| v1::PortMapping {
            protocol: match text(port, &["protocol"]) {
                "UDP" => Protocol::Udp,
                "SCTP" => Protocol::Sctp,
                _ => Protocol::Tcp,
            }
            .into(),
            container_port: small(&port["containerPort"]),
            host_port: small(&port["hostPort"]),
            host_ip: text(port, &["hostIP"]).to_owned(),
        });
    let sysctls = items(&security["sysctls"]).iter();
    v1::PodSandboxConfig {
        metadata: Some(v1::PodSandboxMetadata {
            name: name(pod).to_owned(),
            uid: uid(pod).to_owned(),
            namespace: namespace.to_owned(),
            attempt,
        }),
        // The host has its own name.
        hostname: if uses_host_network(pod) {
            String::new()
        } else {
            hostname
        },
        log_directory: context.directory.join("logs").display().to_string(),
        dns_config: Some(dns(context)),
        port_mappings: if uses_host_network(pod) {
            Vec::new()
        } else {
            ports.collect()
        },
        labels: labels(pod, None),
        linux: Some(v1::LinuxPodSandboxConfig {
            cgroup_parent: cgroup(pod, context.systemd),
            security_context: Some(v1::LinuxSandboxSecurityContext {
                namespace_options: Some(namespaces(pod)),
                run_as_user: number(&security["runAsUser"]),
                // The runtime refuses a group without a user.
                run_as_group: number(&security["runAsGroup"])
                    .filter(|_| security["runAsUser"].is_i64()),
                supplemental_groups_policy: groups_policy(pod),
                selinux_options: selinux(&security["seLinuxOptions"]),
                apparmor: profile(&security["appArmorProfile"]),
                supplemental_groups: groups(pod),
                privileged: items(&spec["containers"])
                    .iter()
                    .any(|container| at(container, &["securityContext", "privileged"]) == true),
                seccomp: Some(seccomp(context, &security["seccompProfile"])),
                ..Default::default()
            }),
            sysctls: sysctls
                .map(|entry| {
                    let get = |key: &str| text(entry, &[key]).to_owned();
                    (get("name"), get("value"))
                })
                .collect(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn small(value: &Value) -> i32 {
    value
        .as_i64()
        .and_then(|value| i32::try_from(value).ok())
        .unwrap_or(0)
}

fn number(value: &Value) -> Option<v1::Int64Value> {
    value.as_i64().map(|value| v1::Int64Value { value })
}

fn groups_policy(pod: &Value) -> i32 {
    let policy = ["spec", "securityContext", "supplementalGroupsPolicy"];
    match text(pod, &policy) {
        "Strict" => v1::SupplementalGroupsPolicy::Strict,
        _ => v1::SupplementalGroupsPolicy::Merge,
    }
    .into()
}

fn selinux(options: &Value) -> Option<v1::SeLinuxOption> {
    let get = |key: &str| text(options, &[key]).to_owned();
    options.is_object().then(|| v1::SeLinuxOption {
        user: get("user"),
        role: get("role"),
        r#type: get("type"),
        level: get("level"),
    })
}

/// A profile for AppArmor. Without one, the runtime uses its own if the kernel supports it.
fn profile(profile: &Value) -> Option<v1::SecurityProfile> {
    profile.is_object().then(|| security_profile(profile))
}

fn labels(pod: &Value, container: Option<&str>) -> HashMap<String, String> {
    let own = [
        (POD_UID, Some(uid(pod))),
        (POD_NAME, Some(name(pod))),
        (POD_NAMESPACE, Some(text(pod, &["metadata", "namespace"]))),
        (CONTAINER_NAME, container),
    ];
    own.into_iter()
        .filter_map(|(key, value)| Some((key.to_owned(), value?.to_owned())))
        .collect()
}

fn namespaces(pod: &Value) -> v1::NamespaceOption {
    let spec = at(pod, &["spec"]);
    let mode = |key: &str| {
        if spec[key] == true {
            NamespaceMode::Node
        } else {
            NamespaceMode::Pod
        }
    };
    let pid = match mode("hostPID") {
        NamespaceMode::Pod if spec["shareProcessNamespace"] != true => NamespaceMode::Container,
        mode => mode,
    };
    v1::NamespaceOption {
        network: mode("hostNetwork").into(),
        pid: pid.into(),
        ipc: mode("hostIPC").into(),
        ..Default::default()
    }
}

/// Kernel parameters that only affect the Pod itself. Upstream allows the same ones.
const SAFE_SYSCTLS: [&str; 12] = [
    "kernel.shm_rmid_forced",
    "net.ipv4.ip_local_port_range",
    "net.ipv4.ip_local_reserved_ports",
    "net.ipv4.ip_unprivileged_port_start",
    "net.ipv4.ping_group_range",
    "net.ipv4.tcp_fin_timeout",
    "net.ipv4.tcp_keepalive_intvl",
    "net.ipv4.tcp_keepalive_probes",
    "net.ipv4.tcp_keepalive_time",
    "net.ipv4.tcp_rmem",
    "net.ipv4.tcp_syncookies",
    "net.ipv4.tcp_wmem",
];

/// The first kernel parameter of a Pod that can affect others.
pub(super) fn unsafe_sysctl(pod: &Value) -> Option<&str> {
    let sysctls = items(at(pod, &["spec", "securityContext", "sysctls"])).iter();
    sysctls
        .map(|sysctl| text(sysctl, &["name"]))
        .find(|name| !SAFE_SYSCTLS.contains(&name.replace('/', ".").as_str()))
}

fn groups(pod: &Value) -> Vec<i64> {
    let security = at(pod, &["spec", "securityContext"]);
    let groups = items(&security["supplementalGroups"]).iter();
    groups
        .chain([&security["fsGroup"]])
        .filter_map(Value::as_i64)
        .collect()
}

/// Files with profiles are in a directory next to those of the Pods.
fn seccomp(context: &Context, profile: &Value) -> v1::SecurityProfile {
    let mut profile = security_profile(profile);
    if !profile.localhost_ref.is_empty() {
        let agent = context.directory.ancestors().nth(2);
        let path = agent.unwrap_or(Path::new("/")).join("seccomp");
        let path = path.join(&profile.localhost_ref);
        profile.localhost_ref = path.display().to_string();
    }
    profile
}

/// Use the restricted default unless the Pod asks for something else.
fn security_profile(profile: &Value) -> v1::SecurityProfile {
    use v1::security_profile::ProfileType;
    let kind = match text(profile, &["type"]) {
        "Unconfined" => ProfileType::Unconfined,
        "Localhost" => ProfileType::Localhost,
        _ => ProfileType::RuntimeDefault,
    };
    v1::SecurityProfile {
        profile_type: kind.into(),
        localhost_ref: text(profile, &["localhostProfile"]).to_owned(),
    }
}

/// The control group of a Pod. The names are those of upstream Kubernetes.
fn cgroup(pod: &Value, systemd: bool) -> String {
    let class = match text(pod, &["status", "qosClass"]) {
        "Burstable" => "burstable",
        "BestEffort" => "besteffort",
        _ => "",
    };
    cgroup_of(uid(pod), class, systemd)
}

/// All control groups that a Pod with this UID can have. Its class is part of the name.
pub(super) fn cgroups(uid: &str, systemd: bool) -> [String; 3] {
    ["", "burstable", "besteffort"].map(|class| cgroup_of(uid, class, systemd))
}

fn cgroup_of(uid: &str, class: &str, systemd: bool) -> String {
    let separator = match (class, systemd) {
        ("", _) => "",
        (_, true) => "-",
        (_, false) => "/",
    };
    if systemd {
        // A dash separates levels in the names of slices.
        let uid = uid.replace('-', "_");
        format!("kubepods{separator}{class}-pod{uid}.slice")
    } else {
        format!("/kubepods{separator}{class}/pod{uid}")
    }
}

fn dns(context: &Context) -> v1::DnsConfig {
    let spec = at(context.pod, &["spec"]);
    let mut config = v1::DnsConfig::default();
    let policy = text(spec, &["dnsPolicy"]);
    let has_host_network = uses_host_network(context.pod);
    if policy != "None" {
        for line in context.resolver.lines() {
            let mut words = line.split_whitespace().map(str::to_owned);
            match words.next().as_deref() {
                Some("nameserver") => config.servers.extend(words.next()),
                Some("search") => config.searches = words.collect(),
                Some("options") => config.options.extend(words),
                _ => {}
            }
        }
        if !has_host_network {
            // Programs that only listen at loopback addresses cannot be reached from Pods.
            config
                .servers
                .retain(|server| !server.starts_with("127.") && server != "::1");
            if config.servers.is_empty() {
                // Nothing answers there, but at once. Resolvers would otherwise try 127.0.0.1.
                config.servers.push(API_ADDRESS.to_string());
            }
        }
    }
    let uses_cluster =
        policy == "ClusterFirstWithHostNet" || policy == "ClusterFirst" && !has_host_network;
    if let Some(server) = context.network.dns_server.as_ref().filter(|_| uses_cluster) {
        let namespace = text(context.pod, &["metadata", "namespace"]);
        let host_searches = std::mem::take(&mut config.searches);
        config = v1::DnsConfig {
            servers: vec![server.clone()],
            searches: vec![
                format!("{namespace}.svc.{CLUSTER_DOMAIN}"),
                format!("svc.{CLUSTER_DOMAIN}"),
                CLUSTER_DOMAIN.to_owned(),
            ],
            // Names with fewer dots are searched in these domains first.
            options: vec!["ndots:5".to_owned()],
        };
        config.searches.extend(host_searches);
    }
    let own = &spec["dnsConfig"];
    let texts = |key: &str| {
        let texts = items(&own[key]).iter().filter_map(Value::as_str);
        texts.map(str::to_owned).collect::<Vec<_>>()
    };
    config.servers.extend(texts("nameservers"));
    config.searches.extend(texts("searches"));
    for option in items(&own["options"]) {
        let name = text(option, &["name"]);
        // Those of the Pod replace others with the same name.
        let present = |present: &String| present.split(':').next() == Some(name);
        config.options.retain(|option| !present(option));
        config.options.push(match option["value"].as_str() {
            Some(value) => format!("{name}:{value}"),
            None => name.to_owned(),
        });
    }
    // Files with more servers are ignored by common resolvers.
    config.servers.truncate(3);
    config
}

/// Read the name servers of the host. The local ones of systemd are not reachable from Pods.
pub(super) fn host_resolver() -> String {
    let read = |path| fs::read_to_string(path).unwrap_or_default();
    let contents = read("/etc/resolv.conf");
    let is_local = contents.lines().any(|line| {
        let address = line.strip_prefix("nameserver").map(str::trim);
        address.is_some_and(|address| address.starts_with("127."))
    });
    let upstream = read("/run/systemd/resolve/resolv.conf");
    if is_local && !upstream.is_empty() {
        upstream
    } else {
        contents
    }
}

/// The volumes with images that a container mounts.
pub(super) fn image_volumes<'a>(pod: &'a Value, container: &'a Value) -> Vec<&'a Value> {
    let volumes = items(at(pod, &["spec", "volumes"]));
    let mut found: Vec<&Value> = Vec::new();
    for entry in items(&container["volumeMounts"]) {
        let volume = volumes
            .iter()
            .find(|volume| volume["name"] == entry["name"]);
        if let Some(volume) = volume.filter(|volume| volume["image"].is_object())
            && !found.iter().any(|other| other["name"] == volume["name"])
        {
            found.push(volume);
        }
    }
    found
}

/// Describe a container. The error explains why the Pod cannot work as it is.
pub(super) fn container(
    context: &Context,
    container: &Value,
    attempt: u32,
    image: &v1::Image,
    volume_images: &HashMap<String, v1::Image>,
) -> Result<v1::ContainerConfig, String> {
    let pod = context.pod;
    let container_name = text(container, &["name"]);
    let variables = environment(context, container)?;
    let mut budget = Budget::new();
    let mut expand = |key: &str| -> Result<Vec<String>, String> {
        let values = items(&container[key]).iter().filter_map(Value::as_str);
        values
            .map(|value| {
                let value = expand(value, &variables, &mut budget)?;
                Ok(String::from_utf8_lossy(&value).into_owned())
            })
            .collect()
    };
    Ok(v1::ContainerConfig {
        metadata: Some(v1::ContainerMetadata {
            name: container_name.to_owned(),
            attempt,
        }),
        image: Some(v1::ImageSpec {
            image: image.id.clone(),
            user_specified_image: text(container, &["image"]).to_owned(),
            ..Default::default()
        }),
        command: expand("command")?,
        args: expand("args")?,
        working_dir: text(container, &["workingDir"]).to_owned(),
        envs: variables
            .iter()
            .map(|(key, value)| v1::KeyValue {
                key: key.clone(),
                value: value.clone(),
            })
            .collect(),
        mounts: mounts(context, container, attempt, &variables, volume_images)?,
        labels: labels(pod, Some(container_name)),
        log_path: log_path(container_name, attempt),
        stdin: container["stdin"] == true,
        stdin_once: container["stdinOnce"] == true,
        tty: container["tty"] == true,
        linux: Some(v1::LinuxContainerConfig {
            resources: Some(resources(pod, container)),
            security_context: Some(security(context, container, image)?),
        }),
        ..Default::default()
    })
}

/// Let a container see the processes of another one.
pub(super) fn share_processes(config: &mut v1::ContainerConfig, target: &str) {
    let security = config
        .linux
        .as_mut()
        .and_then(|linux| linux.security_context.as_mut());
    let options = security.and_then(|security| security.namespace_options.as_mut());
    // In Pods that share all processes, they are visible anyway.
    if let Some(options) = options
        && options.pid() == NamespaceMode::Container
    {
        options.set_pid(NamespaceMode::Target);
        target.clone_into(&mut options.target_id);
    }
}

fn log_path(container: &str, attempt: u32) -> String {
    format!("{container}/{attempt}.log")
}

fn security(
    context: &Context,
    container: &Value,
    image: &v1::Image,
) -> Result<v1::LinuxContainerSecurityContext, String> {
    let pod = context.pod;
    let own = &container["securityContext"];
    let shared = at(pod, &["spec", "securityContext"]);
    let get = |key: &str| {
        if own[key].is_null() {
            &shared[key]
        } else {
            &own[key]
        }
    };
    let user = number(get("runAsUser"));
    if get("runAsNonRoot") == true {
        let image_user = image.uid.as_ref().map(|user| user.value);
        match user.as_ref().map(|user| user.value).or(image_user) {
            Some(0) => return Err("container has runAsNonRoot and image will run as root".into()),
            None if !image.username.is_empty() && image.username != "root" => {
                return Err(format!(
                    "container has runAsNonRoot and image has non-numeric user ({}), cannot verify \
                     user is non-root",
                    image.username
                ));
            }
            None => return Err("container has runAsNonRoot and image will run as root".into()),
            Some(_) => {}
        }
    }
    let group = number(get("runAsGroup"));
    // The runtime refuses a group without a user.
    let (user, username) = match (user, &group) {
        (None, Some(_)) if image.uid.is_none() && !image.username.is_empty() => {
            (None, image.username.clone())
        }
        (None, Some(_)) => {
            let value = image.uid.as_ref().map_or(0, |user| user.value);
            (Some(v1::Int64Value { value }), String::new())
        }
        (user, _) => (user, String::new()),
    };
    let privileged = own["privileged"] == true;
    let capabilities = |key: &str| {
        let names = items(at(own, &["capabilities", key])).iter();
        names.filter_map(Value::as_str).map(str::to_owned).collect()
    };
    let hide = |paths: &[&str]| {
        if privileged || text(own, &["procMount"]) == "Unmasked" {
            Vec::new()
        } else {
            paths.iter().map(|path| (*path).to_owned()).collect()
        }
    };
    Ok(v1::LinuxContainerSecurityContext {
        capabilities: Some(v1::Capability {
            add_capabilities: capabilities("add"),
            drop_capabilities: capabilities("drop"),
            ..Default::default()
        }),
        privileged,
        namespace_options: Some(namespaces(pod)),
        run_as_user: user,
        run_as_username: username,
        run_as_group: group,
        supplemental_groups_policy: groups_policy(pod),
        selinux_options: selinux(get("seLinuxOptions")),
        apparmor: profile(get("appArmorProfile")),
        readonly_rootfs: own["readOnlyRootFilesystem"] == true,
        supplemental_groups: groups(pod),
        no_new_privs: own["allowPrivilegeEscalation"] == false,
        masked_paths: hide(&MASKED_PATHS),
        readonly_paths: hide(&READONLY_PATHS),
        seccomp: Some(seccomp(context, get("seccompProfile"))),
        ..Default::default()
    })
}

#[expect(clippy::cast_possible_truncation, reason = "the values are limited")]
pub(super) fn resources(pod: &Value, container: &Value) -> v1::LinuxContainerResources {
    let amount = |kind: &str, resource: &str| {
        quantity(at(container, &["resources", kind, resource])).unwrap_or(0.0)
    };
    let limit = amount("limits", "cpu");
    let memory = amount("limits", "memory");
    let requested = amount("requests", "memory");
    let shares = (amount("requests", "cpu") * 1024.0).clamp(2.0, 262_144.0);
    v1::LinuxContainerResources {
        cpu_period: if limit > 0.0 { CPU_PERIOD as i64 } else { 0 },
        // The kernel does not accept less than one millisecond.
        cpu_quota: if limit > 0.0 {
            (limit * CPU_PERIOD).max(1000.0) as i64
        } else {
            0
        },
        cpu_shares: shares as i64,
        memory_limit_in_bytes: memory as i64,
        // Containers must not use swap beyond their limit.
        memory_swap_limit_in_bytes: memory as i64,
        oom_score_adj: match text(pod, &["status", "qosClass"]) {
            "Guaranteed" => -997,
            "BestEffort" => 1000,
            // Containers that request more memory are killed later.
            _ => (1000.0 - 1000.0 * requested / total_memory()).clamp(3.0, 999.0) as i64,
        },
        ..Default::default()
    }
}

#[expect(clippy::cast_precision_loss, reason = "an estimate is enough")]
fn total_memory() -> f64 {
    let info = rustix::system::sysinfo();
    (info.totalram as f64 * f64::from(info.mem_unit)).max(1.0)
}

/// Names and values of environment variables. Values from Secrets are not always text.
type Variables = Vec<(String, Vec<u8>)>;

/// Describe Services in variables, in the way of the links that Docker once had.
fn service_variables(services: &[Value]) -> Variables {
    let mut variables = Variables::new();
    let mut set = |name: String, value: String| variables.push((name, value.into_bytes()));
    let upper = |name: &str| name.to_uppercase().replace('-', "_");
    for service in services {
        let prefix = upper(name(service));
        let address = text(service, &["spec", "clusterIP"]);
        set(format!("{prefix}_SERVICE_HOST"), address.to_owned());
        for (index, port) in items(at(service, &["spec", "ports"])).iter().enumerate() {
            let number = port["port"].to_string();
            let protocol = text(port, &["protocol"]);
            let url = format!("{}://{address}:{number}", protocol.to_lowercase());
            if index == 0 {
                set(format!("{prefix}_SERVICE_PORT"), number.clone());
                set(format!("{prefix}_PORT"), url.clone());
            }
            let port_name = text(port, &["name"]);
            if !port_name.is_empty() {
                let name = format!("{prefix}_SERVICE_PORT_{}", upper(port_name));
                set(name, number.clone());
            }
            let prefix = format!("{prefix}_PORT_{number}_{protocol}");
            set(prefix.clone(), url);
            set(format!("{prefix}_PROTO"), protocol.to_lowercase());
            set(format!("{prefix}_PORT"), number);
            set(format!("{prefix}_ADDR"), address.to_owned());
        }
    }
    variables
}

/// Limits what a container gets. Variables can contain each other several times, so that a small Pod
/// could otherwise need more memory than there is. The kernel accepts about as much.
struct Budget(usize);

impl Budget {
    fn new() -> Self {
        Self(2 << 20)
    }

    fn spend(&mut self, bytes: usize) -> Result<(), String> {
        let error = "the environment variables or arguments are too long";
        self.0 = self.0.checked_sub(bytes).ok_or(error)?;
        Ok(())
    }
}

/// Evaluate the environment variables. Later ones can refer to earlier ones.
pub(super) fn environment(context: &Context, container: &Value) -> Result<Variables, String> {
    let mut variables = service_variables(&context.network.services);
    let mut budget = Budget::new();
    let mut set = |variables: &mut Variables, name: String, value: Vec<u8>| {
        budget.spend(name.len() + value.len())?;
        variables.retain(|(existing, _)| *existing != name);
        variables.push((name, value));
        Ok::<_, String>(())
    };
    for source in items(&container["envFrom"]) {
        let prefix = text(source, &["prefix"]);
        for (kind, resource) in [("configMapRef", &CONFIG_MAPS), ("secretRef", &SECRETS)] {
            let reference = &source[kind];
            if reference.is_null() {
                continue;
            }
            let name = text(reference, &["name"]);
            let Some(object) = context.objects.find(resource, name, reference)? else {
                continue;
            };
            for (key, value) in entries(object) {
                // Like upstream, ignore binary data, which is meant for files.
                if !object["data"][key].is_null() {
                    set(&mut variables, format!("{prefix}{key}"), value)?;
                }
            }
        }
    }
    for entry in items(&container["env"]) {
        let name = text(entry, &["name"]);
        let source = &entry["valueFrom"];
        let value = if source.is_null() {
            expand(text(entry, &["value"]), &variables, &mut Budget::new())?
        } else if !source["fieldRef"].is_null() {
            field(context, text(source, &["fieldRef", "fieldPath"]))
                .ok_or_else(|| format!("environment variable {name}: unsupported fieldRef"))?
                .into_bytes()
        } else if !source["resourceFieldRef"].is_null() {
            resource_field(context, container, &source["resourceFieldRef"])
                .ok_or_else(|| {
                    format!("environment variable {name}: unsupported resourceFieldRef")
                })?
                .into_bytes()
        } else {
            let (resource, reference) = if source["secretKeyRef"].is_null() {
                (&CONFIG_MAPS, &source["configMapKeyRef"])
            } else {
                (&SECRETS, &source["secretKeyRef"])
            };
            if reference.is_null() {
                return Err(format!("environment variable {name}: unsupported source"));
            }
            match context.objects.value(resource, reference)? {
                Some(value) => value,
                None => continue,
            }
        };
        set(&mut variables, name.to_owned(), value)?;
    }
    Ok(variables)
}

pub(super) fn field(context: &Context, path: &str) -> Option<String> {
    let pod = context.pod;
    if let Some((parent, rest)) = path.split_once("['") {
        let key = rest.strip_suffix("']")?;
        let parent = parent.strip_prefix("metadata.")?;
        return ["labels", "annotations"]
            .contains(&parent)
            .then(|| text(pod, &["metadata", parent, key]).to_owned());
    }
    Some(match path {
        "metadata.name" | "metadata.namespace" | "metadata.uid" | "spec.nodeName" => {
            let keys: Vec<_> = path.split('.').collect();
            text(pod, &keys).to_owned()
        }
        "spec.serviceAccountName" => match text(pod, &["spec", "serviceAccountName"]) {
            "" => "default".to_owned(),
            name => name.to_owned(),
        },
        "status.hostIP" | "status.hostIPs" => context.host_address.clone(),
        "status.podIP" | "status.podIPs" => context.pod_address.clone(),
        _ => return None,
    })
}

#[expect(clippy::cast_possible_truncation, reason = "the values are limited")]
pub(super) fn resource_field(
    context: &Context,
    container: &Value,
    reference: &Value,
) -> Option<String> {
    let container = match text(reference, &["containerName"]) {
        "" => container,
        name => ["containers", "initContainers"]
            .into_iter()
            .flat_map(|list| items(at(context.pod, &["spec", list])))
            .find(|container| container["name"] == name)?,
    };
    let (kind, resource) = text(reference, &["resource"]).split_once('.')?;
    let amount = quantity(at(container, &["resources", kind, resource]));
    // A container without a limit can use everything that the node has.
    let amount = match amount.filter(|amount| *amount > 0.0) {
        Some(amount) => amount,
        None if kind == "limits" => quantity(&context.capacity[resource])?,
        None => 0.0,
    };
    let divisor = quantity(&reference["divisor"]).filter(|divisor| *divisor > 0.0);
    Some(((amount / divisor.unwrap_or(1.0)).ceil() as i64).to_string())
}

/// Replace `$(NAME)` with the value of a variable. `$$` stands for a dollar sign, and unknown names
/// stay as they are.
fn expand(
    input: &str,
    variables: &[(String, Vec<u8>)],
    budget: &mut Budget,
) -> Result<Vec<u8>, String> {
    Ok(expand_and_check(input, variables, budget)?.0)
}

/// Like [`expand`], but also returns an unknown name if there is one.
fn expand_and_check<'a>(
    input: &'a str,
    variables: &[(String, Vec<u8>)],
    budget: &mut Budget,
) -> Result<(Vec<u8>, Option<&'a str>), String> {
    budget.spend(input.len())?;
    let mut missing = None;
    let mut output = Vec::new();
    let mut rest = input;
    while let Some(position) = rest.find('$') {
        output.extend_from_slice(&rest.as_bytes()[..position]);
        rest = &rest[position + 1..];
        if let Some(after) = rest.strip_prefix('$') {
            output.push(b'$');
            rest = after;
        } else if let Some((name, after)) =
            rest.strip_prefix('(').and_then(|rest| rest.split_once(')'))
        {
            match variables.iter().find(|(key, _)| key == name) {
                Some((_, value)) => {
                    budget.spend(value.len())?;
                    output.extend_from_slice(value);
                }
                None => {
                    missing = Some(name);
                    output.extend_from_slice(format!("$({name})").as_bytes());
                }
            }
            rest = after;
        } else {
            output.push(b'$');
        }
    }
    output.extend_from_slice(rest.as_bytes());
    Ok((output, missing))
}

pub(super) fn volume_directory(context: &Context, name: &str) -> PathBuf {
    context.directory.join("volumes").join(name)
}

/// Get the mounts of a container that is about to start.
fn mounts(
    context: &Context,
    container: &Value,
    attempt: u32,
    variables: &[(String, Vec<u8>)],
    volume_images: &HashMap<String, v1::Image>,
) -> Result<Vec<v1::Mount>, String> {
    let name = text(container, &["name"]);
    let mount = |container_path: &str, host_path: PathBuf| v1::Mount {
        container_path: container_path.to_owned(),
        host_path: host_path.display().to_string(),
        ..Default::default()
    };
    let mut mounts = Vec::new();
    for (index, entry) in items(&container["volumeMounts"]).iter().enumerate() {
        let volume = items(at(context.pod, &["spec", "volumes"]))
            .iter()
            .find(|volume| volume["name"] == entry["name"])
            .ok_or("a volume is missing")?;
        if volume["image"].is_object() {
            // The runtime mounts the image itself, always without writes.
            let image = volume_images
                .get(text(volume, &["name"]))
                .ok_or("the image of a volume is missing")?;
            mounts.push(v1::Mount {
                container_path: text(entry, &["mountPath"]).to_owned(),
                readonly: true,
                image: Some(v1::ImageSpec {
                    image: image.id.clone(),
                    user_specified_image: text(volume, &["image", "reference"]).to_owned(),
                    ..Default::default()
                }),
                image_sub_path: image_sub_path(entry, variables)?,
                ..Default::default()
            });
            continue;
        }
        let mut path = match volume["hostPath"]["path"].as_str() {
            Some(path) => PathBuf::from(path),
            None => match persistent_volume(context, volume)? {
                Some(source) => PathBuf::from(source.path),
                None => volume_directory(context, text(entry, &["name"])),
            },
        };
        let is_readonly = volume["persistentVolumeClaim"]["readOnly"] == true;
        let sub_path = part_of_volume(entry, variables)?;
        let is_generated = volumes::is_generated(volume);
        if is_generated && !sub_path.is_empty() {
            path = inside(&path, &sub_path)
                .map_err(|error| format!("{}: {error}", describe_sub_path(entry)))?;
        } else if !sub_path.is_empty() {
            let directory = context.directory.join(SUB_PATHS).join(name);
            let target = directory.join(index.to_string());
            let part = Path::new(&sub_path);
            match context.namespace {
                Some(namespace) => namespace.bind(&path, part, &target),
                None => sub_path::bind(&path, part, &target),
            }
            .map_err(|error| format!("{}: {error}", describe_sub_path(entry)))?;
            path = target;
        }
        if path.as_os_str().is_empty() {
            path = PathBuf::from("/");
        }
        mounts.push(v1::Mount {
            // The next update would remove changes in generated volumes.
            readonly: entry["readOnly"] == true || is_generated || is_readonly,
            propagation: match text(entry, &["mountPropagation"]) {
                "HostToContainer" => v1::MountPropagation::PropagationHostToContainer,
                "Bidirectional" => v1::MountPropagation::PropagationBidirectional,
                _ => v1::MountPropagation::PropagationPrivate,
            }
            .into(),
            ..mount(text(entry, &["mountPath"]), path)
        });
    }
    let has_mount = |path: &str| {
        let mut entries = items(&container["volumeMounts"]).iter();
        entries.any(|entry| entry["mountPath"] == path)
    };
    if !has_mount("/etc/hosts") {
        mounts.push(mount("/etc/hosts", context.directory.join("hosts")));
    }
    let message = text(container, &["terminationMessagePath"]);
    if !message.is_empty() {
        mounts.push(mount(
            message,
            message_file(&context.directory, name, attempt),
        ));
    }
    Ok(mounts)
}

/// The part of the volume that a container gets. Empty if it gets everything.
fn part_of_volume(mount: &Value, variables: &[(String, Vec<u8>)]) -> Result<String, String> {
    let expression = text(mount, &["subPathExpr"]);
    if expression.is_empty() {
        return Ok(text(mount, &["subPath"]).to_owned());
    }
    let (path, missing) = expand_and_check(expression, variables, &mut Budget::new())?;
    if let Some(name) = missing {
        return Err(format!("subPathExpr {expression:?}: no variable {name}"));
    }
    let path = String::from_utf8(path).map_err(|error| error.to_string())?;
    match check_sub_path(&path) {
        Ok(()) => Ok(path),
        // Everybody who sees the Pod sees this, but the variables can come from a Secret.
        Err(detail) => Err(format!("subPathExpr {expression:?}: the result {detail}")),
    }
}

/// The part of an image that a container mounts. The runtime resolves it, so it gets checked here
/// once more even though the API refuses such paths.
fn image_sub_path(mount: &Value, variables: &[(String, Vec<u8>)]) -> Result<String, String> {
    let path = part_of_volume(mount, variables)?;
    match check_sub_path(&path) {
        Ok(()) => Ok(path),
        Err(detail) => Err(format!("{}: {detail}", describe_sub_path(mount))),
    }
}

/// The path as it is in the Pod, without the values of variables.
fn describe_sub_path(mount: &Value) -> String {
    match text(mount, &["subPathExpr"]) {
        "" => format!("subPath {:?}", text(mount, &["subPath"])),
        expression => format!("subPathExpr {expression:?}"),
    }
}

/// Find a file or directory in a generated volume. The result does not change when the volume is updated.
fn inside(volume: &Path, sub_path: &str) -> Result<PathBuf, String> {
    let resolve = |path: &Path| fs::canonicalize(path).map_err(|error| error.to_string());
    let path = resolve(&volume.join(sub_path))?;
    if path.starts_with(resolve(volume)?) {
        Ok(path)
    } else {
        Err("it leaves the volume".to_owned())
    }
}

/// The file where a container can explain its end.
pub(super) fn message_file(directory: &Path, container: &str, attempt: u32) -> PathBuf {
    let directory = directory.join("messages").join(container);
    directory.join(attempt.to_string())
}

/// Create an empty file for the message, which containers with any user can write.
pub(super) fn create_message_file(
    directory: &Path,
    container: &str,
    attempt: u32,
) -> io::Result<()> {
    let path = message_file(directory, container, attempt);
    fs::create_dir_all(path.parent().unwrap_or(directory))?;
    fs::write(&path, "")?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o666))
}

/// Create the files and directories that the Pod needs on the host.
pub(super) fn prepare(context: &Context) -> io::Result<()> {
    let pod = context.pod;
    if crate::api::devices::claims_devices(pod) {
        let message = "resource claims need drivers for devices, which kubelik does not have";
        return Err(io::Error::other(message));
    }
    for directory in ["logs", "volumes", "messages"] {
        fs::create_dir_all(context.directory.join(directory))?;
    }
    for volume in items(at(pod, &["spec", "volumes"])) {
        prepare_volume(context, volume)
            .map_err(|error| io::Error::other(format!("volume {}: {error}", volume["name"])))?;
    }
    for (volume, path) in volumes::mount_points(pod) {
        volumes::create_mount_point(&volume_directory(context, &volume), &path)?;
    }
    fs::write(context.directory.join("hosts"), hosts(context))
}

/// The group that gets access to the volumes of a Pod.
fn fs_group(pod: &Value) -> Option<u32> {
    let group = at(pod, &["spec", "securityContext", "fsGroup"]).as_i64();
    group.and_then(|group| u32::try_from(group).ok())
}

/// Where the files of a PersistentVolume are.
struct Persistent<'a> {
    path: &'a str,
    /// The type of a `hostPath`. `None` for local volumes.
    host_path: Option<&'a str>,
}

/// Follow a volume of a Pod to its PersistentVolume. `None` if the volume has another type.
fn persistent_volume<'a>(
    context: &'a Context,
    volume: &Value,
) -> Result<Option<Persistent<'a>>, String> {
    let volume_name = text(volume, &["name"]);
    let (claim, is_ephemeral) = if volume["ephemeral"].is_null() {
        let claim = text(volume, &["persistentVolumeClaim", "claimName"]);
        (claim.to_owned(), false)
    } else {
        (format!("{}-{volume_name}", name(context.pod)), true)
    };
    if claim.is_empty() {
        return Ok(None);
    }
    let volume = context.objects.claimed(context.pod, &claim, is_ephemeral)?;
    let spec = at(volume, &["spec"]);
    if spec["volumeMode"] == "Block" {
        return Err("volumes with the mode Block are not supported".to_owned());
    }
    let local = text(spec, &["local", "path"]);
    let host = text(spec, &["hostPath", "path"]);
    if !local.is_empty() {
        let (path, host_path) = (local, None);
        Ok(Some(Persistent { path, host_path }))
    } else if !host.is_empty() {
        let (path, host_path) = (host, Some(text(spec, &["hostPath", "type"])));
        Ok(Some(Persistent { path, host_path }))
    } else {
        Err(format!(
            "the type of persistentvolume {:?} is not supported, only local and hostPath",
            name(volume)
        ))
    }
}

fn prepare_persistent(context: &Context, volume: &Value, source: &Persistent) -> io::Result<()> {
    let path = Path::new(source.path);
    if let Some(kind) = source.host_path {
        return prepare_host_path(path, kind);
    }
    // An empty directory would hide that the data is missing.
    if !path.is_dir() {
        let message = format!("the directory {path:?} of the volume does not exist");
        return Err(io::Error::other(message));
    }
    // This shows that the group already has access, so that it only happens once for each Pod.
    let marker = volume_directory(context, text(volume, &["name"]));
    let is_readonly = volume["persistentVolumeClaim"]["readOnly"] == true;
    let Some(group) = fs_group(context.pod).filter(|_| !is_readonly && !marker.exists()) else {
        return Ok(());
    };
    let policy = ["spec", "securityContext", "fsGroupChangePolicy"];
    let only_mismatch = at(context.pod, &policy) == "OnRootMismatch";
    match context.namespace {
        Some(namespace) => namespace.give_access(path, group, only_mismatch)?,
        None => tree::give_access(path, group, only_mismatch)?,
    }
    fs::create_dir(marker)
}

fn prepare_volume(context: &Context, volume: &Value) -> io::Result<()> {
    if let Some(path) = volume["hostPath"]["path"].as_str() {
        return prepare_host_path(Path::new(path), text(volume, &["hostPath", "type"]));
    }
    if volumes::is_generated(volume) {
        return volumes::write(context, volume);
    }
    if let Some(source) = persistent_volume(context, volume).map_err(io::Error::other)? {
        return prepare_persistent(context, volume, &source);
    }
    if volume["image"].is_object() {
        // The runtime mounts it.
        return Ok(());
    }
    let empty = &volume["emptyDir"];
    if empty.is_null() {
        return Err(io::Error::other("this volume type is not supported yet"));
    }
    let path = volume_directory(context, text(volume, &["name"]));
    let group = fs_group(context.pod);
    match text(empty, &["medium"]) {
        "" => {}
        "Memory" => {
            fs::create_dir_all(&path)?;
            let size = memory_size(context, empty);
            return match context.namespace {
                Some(namespace) => namespace.share_memory(&path, size, group),
                None => namespace::share_memory(&path, size, group),
            };
        }
        medium => {
            let message = format!("emptyDir with the medium {medium} is not supported yet");
            return Err(io::Error::other(message));
        }
    }
    // A restarted agent must not change the permissions that containers have set.
    if !path.exists() {
        fs::create_dir(&path)?;
        let result = match (context.namespace, group) {
            (Some(namespace), Some(group)) => namespace.share(&path, group),
            _ => namespace::share(&path, group),
        };
        if let Err(error) = result {
            // The next attempt must not take it for complete.
            let _ = fs::remove_dir(&path);
            return Err(error);
        }
    }
    Ok(())
}

/// The size of a volume in memory in bytes.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the values are positive"
)]
fn memory_size(context: &Context, volume: &Value) -> u64 {
    let limit = quantity(&volume["sizeLimit"]).filter(|limit| *limit > 0.0);
    let memory = quantity(&context.capacity["memory"]).unwrap_or(0.0);
    limit.map_or(memory, |limit| limit.min(memory)) as u64
}

fn prepare_host_path(path: &Path, kind: &str) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    match kind {
        "DirectoryOrCreate" => return fs::create_dir_all(path),
        "FileOrCreate" if !path.exists() => return fs::write(path, ""),
        "" => return Ok(()),
        _ => {}
    }
    let file_type = fs::metadata(path)?.file_type();
    let is_right = match kind {
        "Directory" => file_type.is_dir(),
        "File" | "FileOrCreate" => file_type.is_file(),
        "Socket" => file_type.is_socket(),
        "CharDevice" => file_type.is_char_device(),
        "BlockDevice" => file_type.is_block_device(),
        _ => false,
    };
    if is_right {
        Ok(())
    } else {
        Err(io::Error::other(format!("hostPath is not of type {kind}")))
    }
}

/// The contents of `/etc/hosts`, which Pods with the network of the host share with it.
fn hosts(context: &Context) -> String {
    let pod = context.pod;
    let mut hosts = if uses_host_network(pod) {
        let hosts = fs::read_to_string("/etc/hosts").unwrap_or_default();
        format!("# Kubernetes-managed hosts file (host network).\n{hosts}")
    } else {
        format!(
            "# Kubernetes-managed hosts file.\n127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n{}\t{}\n",
            context.pod_address,
            match full_name(pod) {
                Some(full_name) => format!("{full_name}\t{}", hostname(pod)),
                None => hostname(pod).to_owned(),
            }
        )
    };
    for alias in items(at(pod, &["spec", "hostAliases"])) {
        let names: Vec<_> = items(&alias["hostnames"])
            .iter()
            .filter_map(Value::as_str)
            .collect();
        hosts.push_str(&format!("{}\t{}\n", text(alias, &["ip"]), names.join("\t")));
    }
    hosts
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use serde_json::json;

    use super::*;

    fn pod() -> Value {
        json!({
            "metadata": {
                "name": "web",
                "namespace": "demo",
                "uid": "1-2-3",
                "labels": {"app": "web"},
            },
            "spec": {"nodeName": "node-1", "containers": []},
            "status": {"qosClass": "Burstable"},
        })
    }

    fn capacity() -> &'static Value {
        static CAPACITY: LazyLock<Value> = LazyLock::new(|| json!({"cpu": "4", "memory": "8Gi"}));
        &CAPACITY
    }

    fn context<'a>(pod: &'a Value, directory: &Path) -> Context<'a> {
        Context {
            pod,
            directory: directory.to_owned(),
            host_address: "192.168.1.5".to_owned(),
            pod_address: "10.42.0.7".to_owned(),
            capacity: capacity(),
            systemd: true,
            resolver: "nameserver 1.1.1.1\nsearch lan\n".to_owned(),
            namespace: None,
            objects: Objects::default(),
            network: Default::default(),
            tokens: Arc::new(Issuer::random()),
        }
    }

    fn build(pod: &Value, container_spec: &Value) -> Result<v1::ContainerConfig, String> {
        let image = v1::Image {
            id: "sha256:1".to_owned(),
            ..Default::default()
        };
        container(
            &context(pod, Path::new("/pods/1")),
            container_spec,
            2,
            &image,
            &HashMap::from([(
                "pictures".to_owned(),
                v1::Image {
                    id: "sha256:2".to_owned(),
                    ..Default::default()
                },
            )]),
        )
    }

    #[test]
    fn images_are_mounted_by_the_runtime() {
        let pod = json!({"metadata": {"name": "web", "uid": "1"}, "spec": {"volumes": [
            {"name": "pictures", "image": {"reference": "example.com/pictures:1", "pullPolicy": "Always"}},
        ]}});
        let container_spec = json!({"name": "main", "volumeMounts": [
            {"name": "pictures", "mountPath": "/pictures", "subPath": "cats"},
        ]});
        assert_eq!(image_volumes(&pod, &container_spec).len(), 1);
        let config = build(&pod, &container_spec).expect("config");
        let mount = config
            .mounts
            .iter()
            .find(|mount| mount.container_path == "/pictures")
            .expect("mount");
        assert!(mount.readonly && mount.host_path.is_empty());
        assert_eq!(
            mount.image.as_ref().map(|image| image.image.as_str()),
            Some("sha256:2")
        );
        assert_eq!(mount.image_sub_path, "cats");
        let escape = json!({"name": "main", "volumeMounts": [
            {"name": "pictures", "mountPath": "/pictures", "subPath": "../cats"},
        ]});
        assert!(build(&pod, &escape).is_err());
    }

    #[test]
    fn variables_cannot_need_all_memory() {
        let mut variables = vec![json!({"name": "V0", "value": "x".repeat(1000)})];
        for index in 1..40 {
            let previous = format!("$(V{})", index - 1);
            let value = previous.repeat(2);
            variables.push(json!({"name": format!("V{index}"), "value": value}));
        }
        assert!(build(&pod(), &json!({"name": "main", "env": variables})).is_err());
        let argument = "$(V0)".repeat(10_000);
        let container = json!({"name": "main", "env": variables[..1], "args": [argument]});
        assert!(build(&pod(), &container).is_err());
        let container = json!({"name": "main", "env": variables[..5], "args": ["$(V4)"]});
        assert!(build(&pod(), &container).is_ok());
    }

    #[test]
    fn variables_are_evaluated_in_order() {
        let config = build(
            &pod(),
            &json!({
                "name": "main",
                "args": ["$(URL)", "$$(URL)", "$(MISSING)", "a$"],
                "resources": {"limits": {"memory": "2Mi"}},
                "env": [
                    {"name": "HOST", "valueFrom": {"fieldRef": {"fieldPath": "status.podIP"}}},
                    {"name": "URL", "value": "http://$(HOST):$(PORT)"},
                    {"name": "PORT", "value": "80"},
                    {"name": "APP", "valueFrom": {"fieldRef": {"fieldPath": "metadata.labels['app']"}}},
                    {"name": "LIMIT", "valueFrom": {"resourceFieldRef": {
                        "resource": "limits.memory", "divisor": "1Ki",
                    }}},
                    {"name": "OPTIONAL", "valueFrom": {"secretKeyRef": {
                        "name": "a", "key": "b", "optional": true,
                    }}},
                ],
            }),
        )
        .expect("build");
        assert_eq!(
            config.args,
            ["http://10.42.0.7:$(PORT)", "$(URL)", "$(MISSING)", "a$"]
        );
        let variables: Vec<_> = config
            .envs
            .iter()
            .map(|entry| format!("{}={}", entry.key, String::from_utf8_lossy(&entry.value)))
            .collect();
        assert_eq!(
            variables,
            [
                "HOST=10.42.0.7",
                "URL=http://10.42.0.7:$(PORT)",
                "PORT=80",
                "APP=web",
                "LIMIT=2048"
            ]
        );
        // Values do not have to be text, but arguments do.
        let map = json!({"kind": "ConfigMap", "data": {"PORT": "81", "MODE": "a"}});
        let secret = json!({"kind": "Secret", "data": {"KEY": "/wA="}});
        let document = pod();
        let mut context = context(&document, Path::new("/pods/1"));
        context.objects = Objects::from([("ConfigMap", "app", map), ("Secret", "key", secret)]);
        let container = json!({
            "envFrom": [
                {"configMapRef": {"name": "app"}},
                {"prefix": "APP_", "secretRef": {"name": "key"}},
                {"secretRef": {"name": "missing", "optional": true}},
            ],
            "env": [
                {"name": "PORT", "value": "$(PORT)0"},
                {"name": "RAW", "valueFrom": {"secretKeyRef": {"name": "key", "key": "KEY"}}},
            ],
        });
        let mut variables = environment(&context, &container).expect("variables");
        variables.sort();
        let expected = [
            ("APP_KEY", &b"\xff\0"[..]),
            ("MODE", b"a"),
            ("PORT", b"810"),
            ("RAW", b"\xff\0"),
        ];
        assert_eq!(
            variables,
            expected.map(|(name, value)| (name.to_owned(), value.to_vec()))
        );

        let needs_secret = json!({"name": "main", "env": [
            {"name": "A", "valueFrom": {"secretKeyRef": {"name": "b", "key": "c"}}},
        ]});
        assert!(build(&pod(), &needs_secret).is_err());
    }

    #[test]
    fn security_settings_have_safe_defaults() {
        let security = |container: Value| {
            let linux = build(&pod(), &container)?.linux.expect("linux");
            Ok::<_, String>(linux.security_context.expect("security context"))
        };
        let default = security(json!({"name": "main"})).expect("build");
        assert!(!default.privileged && !default.masked_paths.is_empty());
        let runtime_default = v1::security_profile::ProfileType::RuntimeDefault;
        assert_eq!(
            default.seccomp.expect("seccomp").profile_type(),
            runtime_default
        );

        let local = json!({"type": "Localhost", "localhostProfile": "a/b.json"});
        let local = security(json!({"name": "main", "securityContext": {
            "seccompProfile": local, "appArmorProfile": local,
        }}));
        let local = local.expect("build");
        let seccomp = local.seccomp.expect("seccomp").localhost_ref;
        assert!(
            seccomp.starts_with('/') && seccomp.ends_with("/seccomp/a/b.json"),
            "{seccomp}"
        );
        assert_eq!(local.apparmor.expect("AppArmor").localhost_ref, "a/b.json");

        let strict = json!({"name": "main", "securityContext": {
            "runAsUser": 1000,
            "runAsNonRoot": true,
            "allowPrivilegeEscalation": false,
            "capabilities": {"drop": ["ALL"]},
        }});
        let strict = security(strict).expect("build");
        assert!(strict.no_new_privs);
        assert_eq!(
            strict.capabilities.expect("capabilities").drop_capabilities,
            ["ALL"]
        );
        for user in [json!(0), json!(null)] {
            let root = json!({"runAsNonRoot": true, "runAsUser": user});
            assert!(security(json!({"name": "main", "securityContext": root})).is_err());
        }
        // The runtime refuses a group without a user.
        let group = json!({"name": "main", "securityContext": {"runAsGroup": 3000}});
        let group = security(group).expect("build");
        assert_eq!(group.run_as_user.map(|user| user.value), Some(0));
        let privileged = json!({"name": "main", "securityContext": {"privileged": true}});
        assert!(security(privileged).expect("build").masked_paths.is_empty());
    }

    #[test]
    fn resources_become_limits() {
        let container = json!({"resources": {
            "limits": {"cpu": "500m", "memory": "64Mi"},
            "requests": {"cpu": "250m"},
        }});
        let limits = resources(&pod(), &container);
        assert_eq!((limits.cpu_quota, limits.cpu_period), (50_000, 100_000));
        assert_eq!(
            (limits.cpu_shares, limits.memory_limit_in_bytes),
            (256, 64 << 20)
        );
        let limits = resources(&pod(), &json!({}));
        assert_eq!(
            (
                limits.cpu_quota,
                limits.cpu_shares,
                limits.memory_limit_in_bytes
            ),
            (0, 2, 0)
        );
    }

    #[test]
    fn sandboxes_follow_the_pod() {
        let mut document = pod();
        document["spec"] = json!({
            "containers": [{"ports": [
                {"containerPort": 80, "hostPort": 8080, "protocol": "TCP"},
                {"containerPort": 81},
            ]}],
            "dnsConfig": {"nameservers": ["9.9.9.9"], "options": [{"name": "ndots", "value": "2"}]},
        });
        let config = sandbox(&context(&document, Path::new("/pods/1")), 0);
        assert_eq!(config.hostname, "web");
        document["spec"]["subdomain"] = "sub".into();
        let named = context(&document, Path::new("/pods/1"));
        assert_eq!(sandbox(&named, 0).hostname, "web");
        let entry = "\tweb.sub.demo.svc.cluster.local\tweb\n";
        assert!(hosts(&named).contains(entry), "{}", hosts(&named));
        assert_eq!(config.port_mappings.len(), 1);
        let first = moved_port("127.0.0.1", 8080, &HashSet::new());
        let second = moved_port("127.0.0.1", 8080, &HashSet::from([first]));
        assert_ne!(first, second);
        let mut namespaced = config.clone();
        namespaced.port_mappings[0].host_ip = "127.0.0.1".to_owned();
        let port = Port {
            protocol: "tcp".to_owned(),
            address: "127.0.0.1".to_owned(),
            number: 8080,
            target: Some(first),
        };
        assert_eq!(
            take_host_ports(&mut namespaced, HashSet::new()),
            std::slice::from_ref(&port)
        );
        let [direct, moved] = &namespaced.port_mappings[..] else {
            panic!("two mappings are necessary");
        };
        assert_eq!(
            (direct.host_ip.as_str(), direct.host_port),
            ("127.0.0.1", 8080)
        );
        assert_eq!((moved.host_ip.as_str(), moved.container_port), ("", 80));
        assert_eq!(Some(moved.host_port), port.target);
        assert!((61_000..65_535).contains(&moved.host_port));

        let mut namespaced = config.clone();
        namespaced.port_mappings[0].host_ip = "0.0.0.0".to_owned();
        assert_eq!(
            take_host_ports(&mut namespaced, HashSet::new())[0].target,
            None
        );
        assert_eq!(namespaced.port_mappings, config.port_mappings);
        let dns = config.dns_config.expect("dns");
        assert_eq!(dns.servers, ["1.1.1.1", "9.9.9.9"]);
        assert_eq!(
            (dns.searches, dns.options),
            (vec!["lan".to_owned()], vec!["ndots:2".to_owned()])
        );
        let linux = config.linux.expect("linux");
        assert_eq!(linux.cgroup_parent, "kubepods-burstable-pod1_2_3.slice");
        assert_eq!(cgroup(&document, false), "/kubepods/burstable/pod1-2-3");
        let all = cgroups("1-2-3", true);
        assert_eq!(all[0], "kubepods-pod1_2_3.slice");
        assert!(all.contains(&cgroup(&document, true)));

        document["spec"]["hostNetwork"] = true.into();
        let config = sandbox(&context(&document, Path::new("/pods/1")), 0);
        assert!(config.hostname.is_empty() && config.port_mappings.is_empty());
    }

    #[test]
    fn sub_paths_can_contain_variables() {
        let variables = [
            ("POD".to_owned(), b"web".to_vec()),
            ("ROOT".to_owned(), b"/etc".to_vec()),
        ];
        let sub_path =
            |expression: &str| part_of_volume(&json!({"subPathExpr": expression}), &variables);
        assert_eq!(sub_path("a/$(POD)").as_deref(), Ok("a/web"));
        assert!(sub_path("$(OTHER)").is_err());
        // The value can be from a Secret.
        let error = sub_path("$(ROOT)").expect_err("absolute path");
        assert!(!error.contains("etc"), "{error}");
        let mount = json!({"subPathExpr": "$(ROOT)", "subPath": ""});
        assert_eq!(describe_sub_path(&mount), "subPathExpr \"$(ROOT)\"");
    }

    #[test]
    fn resource_fields_have_defaults() {
        let document = json!({"spec": {
            "initContainers": [{"name": "init", "resources": {"limits": {"cpu": "250m"}}}],
            "containers": [{"name": "main"}],
        }});
        let context = context(&document, Path::new("/pods/1"));
        let field = |container: &str, resource: &str, divisor: &str| {
            let reference =
                json!({"containerName": container, "resource": resource, "divisor": divisor});
            resource_field(&context, &Value::Null, &reference)
        };
        assert_eq!(field("init", "limits.cpu", "1m").as_deref(), Some("250"));
        assert_eq!(field("main", "limits.cpu", "0").as_deref(), Some("4"));
        assert_eq!(
            field("main", "limits.memory", "1Mi").as_deref(),
            Some("8192")
        );
        assert_eq!(field("main", "requests.cpu", "1m").as_deref(), Some("0"));
        assert_eq!(field("other", "limits.cpu", "1"), None);

        let size = |limit: Value| memory_size(&context, &json!({"sizeLimit": limit}));
        assert_eq!(size(Value::Null), 8 << 30);
        assert_eq!(size("1Mi".into()), 1 << 20);
        assert_eq!(size("1Ti".into()), 8 << 30);
    }

    #[test]
    fn pods_use_the_dns_server_of_the_cluster() {
        let resolve = |policy: &str, host_network: bool, resolver: &str, has_server: bool| {
            let mut document = pod();
            document["metadata"]["namespace"] = "shop".into();
            document["spec"]["dnsPolicy"] = policy.into();
            document["spec"]["hostNetwork"] = host_network.into();
            let mut context = context(&document, Path::new("/pods/1"));
            context.resolver = resolver.to_owned();
            context.network.dns_server = has_server.then(|| "10.43.0.10".to_owned());
            let config = dns(&context);
            let lists = [config.servers, config.searches, config.options];
            lists.map(|list| list.join(" "))
        };
        let host = "nameserver 192.0.2.1\nsearch lan\n";
        let cluster = [
            "10.43.0.10",
            "shop.svc.cluster.local svc.cluster.local cluster.local lan",
            "ndots:5",
        ];
        assert_eq!(resolve("ClusterFirst", false, host, true), cluster);
        assert_eq!(
            resolve("ClusterFirstWithHostNet", true, host, true),
            cluster
        );
        let outside = ["192.0.2.1", "lan", ""];
        assert_eq!(resolve("ClusterFirst", true, host, true), outside);
        assert_eq!(resolve("ClusterFirst", false, host, false), outside);
        assert_eq!(resolve("Default", false, host, true), outside);
        assert_eq!(resolve("None", false, host, true), ["", "", ""]);
        // Only the host itself reaches its loopback addresses.
        let local = "nameserver 127.0.0.1\n";
        assert_eq!(resolve("Default", false, local, true)[0], "10.43.0.1");
        assert_eq!(resolve("Default", true, local, true)[0], "127.0.0.1");
    }

    #[test]
    fn services_are_in_the_environment() {
        let service = |namespace: &str, name: &str, address: &str| {
            let port = json!({"name": "http-alt", "port": 80, "protocol": "TCP"});
            json!({
                "metadata": {"name": name, "namespace": namespace},
                "spec": {"clusterIP": address, "ports": [port]},
            })
        };
        let all = vec![
            service("default", "kubernetes", "10.43.0.1"),
            service("shop", "web-app", "10.43.1.1"),
            service("shop", "headless", "None"),
            service("other", "db", "10.43.1.2"),
        ];
        let names = |pod: &Value, services: Vec<Value>| {
            let services = visible_services(pod, services);
            let names = services.iter().map(|service| name(service).to_owned());
            names.collect::<Vec<_>>()
        };
        let mut pod = json!({"metadata": {"namespace": "shop"}, "spec": {}});
        assert_eq!(names(&pod, all.clone()), ["kubernetes", "web-app"]);
        pod["spec"]["enableServiceLinks"] = false.into();
        assert_eq!(names(&pod, all.clone()), ["kubernetes"]);

        let variables = service_variables(&all[1..2]);
        let variables: Vec<_> = variables
            .into_iter()
            .map(|(name, value)| format!("{name}={}", String::from_utf8_lossy(&value)))
            .collect();
        assert_eq!(
            variables,
            [
                "WEB_APP_SERVICE_HOST=10.43.1.1",
                "WEB_APP_SERVICE_PORT=80",
                "WEB_APP_PORT=tcp://10.43.1.1:80",
                "WEB_APP_SERVICE_PORT_HTTP_ALT=80",
                "WEB_APP_PORT_80_TCP=tcp://10.43.1.1:80",
                "WEB_APP_PORT_80_TCP_PROTO=tcp",
                "WEB_APP_PORT_80_TCP_PORT=80",
                "WEB_APP_PORT_80_TCP_ADDR=10.43.1.1",
            ]
        );
    }

    #[test]
    fn volumes_are_created_once() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let mut document = pod();
        document["spec"]["volumes"] = json!([{"name": "data", "emptyDir": {}}]);
        let context = context(&document, directory.path());
        prepare(&context).expect("prepare");
        let data = directory.path().join("volumes/data");
        fs::write(data.join("file"), "contents").expect("write");
        prepare(&context).expect("prepare again");
        assert!(data.join("file").exists());
        create_message_file(directory.path(), "main", 1).expect("create message file");
        let message = fs::metadata(directory.path().join("messages/main/1")).expect("metadata");
        assert_eq!(message.permissions().mode() & 0o777, 0o666);
        let hosts = fs::read_to_string(directory.path().join("hosts")).expect("read hosts");
        assert!(hosts.contains("10.42.0.7\tweb\n"), "{hosts}");

        for volume in [
            json!({"name": "a", "configMap": {"name": "b"}}),
            json!({"name": "a", "nfs": {"path": "/"}}),
            json!({"name": "a", "emptyDir": {"medium": "HugePages"}}),
            json!({"name": "a", "hostPath": {"path": "/etc", "type": "File"}}),
            json!({"name": "a", "hostPath": {"path": "/missing", "type": "Directory"}}),
        ] {
            assert!(prepare_volume(&context, &volume).is_err(), "{volume}");
        }
    }
}
