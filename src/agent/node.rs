//! The Node object that represents this machine.

use std::fs;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use rustix::fs::statvfs;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::watch;
use tokio::time::sleep;
use tracing::{info, warn};

use super::containerd::POD_NETWORK;
use super::cri::Client;
use super::{Error, blocking};
use crate::KUBERNETES_VERSION;
use crate::VERSION;
use crate::api::document::{at, items, now_timestamp, precise_timestamp};
use crate::api::service::API_ADDRESS;
use crate::api::{ApiError, FieldValidation, LEASES, NODES, Part, PatchType, Registry, Scope};

/// How often the node shows that it is alive.
const HEARTBEAT: StdDuration = StdDuration::from_secs(10);
/// How often the address of the host is compared.
const ADDRESS_CHECK: StdDuration = StdDuration::from_secs(5);
const LEASE_NAMESPACE: &str = "kube-node-lease";
const MAX_PODS: u32 = 110;

fn scope() -> Scope {
    Scope {
        resource: &NODES,
        namespace: None,
    }
}

/// Create the node, or adapt what an earlier start created. It is not ready yet.
pub(super) fn register(registry: &Registry, name: &str) -> Result<(), ApiError> {
    let labels = json!({
        "kubernetes.io/hostname": name,
        "kubernetes.io/os": "linux",
        "kubernetes.io/arch": crate::architecture(),
        "node-role.kubernetes.io/control-plane": "",
    });
    let node = json!({"metadata": {"name": name, "labels": labels}});
    let validation = FieldValidation::Ignore;
    match registry.create(&scope(), node.clone(), validation) {
        Ok(_) => info!("registered node {name}"),
        Err(error) if error.reason == "AlreadyExists" => {
            registry.patch(
                &scope(),
                name,
                Part::Main,
                PatchType::Merge,
                &node,
                validation,
            )?;
        }
        Err(error) => return Err(error),
    }
    set_ready(registry, name, Err(STARTING))
}

pub(super) fn exists(registry: &Registry, name: &str) -> Result<bool, ApiError> {
    match registry.get(&scope(), name) {
        Err(error) if error.code == 404 => Ok(false),
        result => result.map(|_| true),
    }
}

/// Why the node is not ready at first.
pub(crate) const STARTING: &str = "the container runtime is starting";

/// Set the `Ready` condition. The error is the reason why the node is not ready.
pub(super) fn set_ready(
    registry: &Registry,
    name: &str,
    state: Result<(), &str>,
) -> Result<(), ApiError> {
    let node = registry.get(&scope(), name)?;
    let (status, reason, message) = match state {
        Ok(()) => ("True", "KubeletReady", "the node can run pods"),
        Err(message) => ("False", "KubeletNotReady", message),
    };
    let previous = items(at(&node, &["status", "conditions"]))
        .iter()
        .find(|condition| condition["type"] == "Ready");
    if previous
        .is_some_and(|previous| previous["status"] == status && previous["message"] == message)
    {
        return Ok(());
    }
    let now = now_timestamp();
    let transition = previous
        .filter(|previous| previous["status"] == status)
        .map_or(json!(now), |previous| {
            previous["lastTransitionTime"].clone()
        });
    let patch = json!({"status": {"conditions": [{
        "type": "Ready",
        "status": status,
        "reason": reason,
        "message": message,
        "lastHeartbeatTime": now,
        "lastTransitionTime": transition,
    }]}});
    patch_status(registry, name, &patch)
}

pub(super) fn patch_status(registry: &Registry, name: &str, patch: &Value) -> Result<(), ApiError> {
    registry.patch(
        &scope(),
        name,
        Part::Status,
        PatchType::Strategic,
        patch,
        FieldValidation::Ignore,
    )?;
    Ok(())
}

/// Describe the machine.
pub(super) fn describe(
    registry: &Registry,
    name: &str,
    address: IpAddr,
    capacity: &Value,
    runtime: &str,
) -> Result<(), ApiError> {
    let read = |path: &str| {
        fs::read_to_string(path)
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let version = format!("v{KUBERNETES_VERSION}+kubelik-{VERSION}");
    let patch = json!({"status": {
        "capacity": capacity,
        "allocatable": capacity,
        "addresses": [
            {"type": "InternalIP", "address": address.to_string()},
            {"type": "Hostname", "address": name},
        ],
        "nodeInfo": {
            "architecture": crate::architecture(),
            "operatingSystem": "linux",
            "kernelVersion": read("/proc/sys/kernel/osrelease"),
            "bootID": read("/proc/sys/kernel/random/boot_id"),
            "machineID": read("/etc/machine-id"),
            "systemUUID": read("/sys/class/dmi/id/product_uuid"),
            "osImage": os_name(&read("/etc/os-release")),
            "containerRuntimeVersion": runtime,
            "kubeletVersion": version,
            "kubeProxyVersion": "",
        },
    }});
    patch_status(registry, name, &patch)
}

/// The resources of the machine. Pods can use all of them.
pub(super) fn capacity(data: &Path) -> Value {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let memory = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    json!({
        "cpu": cpus.to_string(),
        "memory": format!("{}Ki", total_memory(&memory)),
        "ephemeral-storage": format!("{}Ki", total_storage(data)),
        "pods": MAX_PODS.to_string(),
    })
}

/// The total memory in KiB.
fn total_memory(meminfo: &str) -> u64 {
    meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|value| value.trim().trim_end_matches("kB").trim().parse().ok())
        .unwrap_or(0)
}

/// The size of the file system in KiB.
fn total_storage(path: &Path) -> u64 {
    statvfs(path).map_or(0, |stat| stat.f_blocks * (stat.f_frsize / 1024).max(1))
}

fn os_name(release: &str) -> String {
    let name = release
        .lines()
        .find_map(|line| line.strip_prefix("PRETTY_NAME="));
    name.unwrap_or("Linux").trim_matches('"').to_owned()
}

/// The address that other machines would use. The configured one if it is specific, otherwise the
/// one of the default route.
pub(super) fn address(configured: IpAddr) -> IpAddr {
    if !configured.is_unspecified() && !configured.is_loopback() {
        return configured;
    }
    let interfaces = || {
        let table = fs::read_to_string("/proc/net/fib_trie").unwrap_or_default();
        local_addresses(&table).next()
    };
    // Without a default route, for example in an isolated network, use any address.
    let address = routed_address()
        .ok()
        .or_else(|| interfaces().map(IpAddr::V4));
    address.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

/// The address of the default route.
fn routed_address() -> std::io::Result<IpAddr> {
    // Connecting a UDP socket only selects a route. Nothing is sent.
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9))?;
    Ok(socket.local_addr()?.ip())
}

/// Follow the address of this host, which changes for example when a laptop joins another network.
pub(super) async fn follow_address(configured: IpAddr, current: Arc<watch::Sender<IpAddr>>) {
    if !configured.is_unspecified() && !configured.is_loopback() {
        return;
    }
    loop {
        sleep(ADDRESS_CHECK).await;
        let Ok(new) = routed_address() else {
            // Another address can be that of a bridge for containers, so that it is only better if
            // the previous one is gone.
            let table = fs::read_to_string("/proc/net/fib_trie").unwrap_or_default();
            let previous = *current.borrow();
            if !local_addresses(&table).any(|address| previous == IpAddr::V4(address))
                && let Some(new) = local_addresses(&table).next()
            {
                current.send_replace(new.into());
                info!("the address of the node is now {new}, without a default route");
            }
            continue;
        };
        let is_new = !new.is_loopback()
            && current.send_if_modified(|current| std::mem::replace(current, new) != new);
        if is_new {
            info!("the address of the node is now {new}");
        }
    }
}

/// Find the addresses of this host in the routing table of the kernel, apart from loopback
/// addresses and those of Pods and Services.
fn local_addresses(table: &str) -> impl Iterator<Item = Ipv4Addr> {
    let pods = POD_NETWORK.trim_end_matches("0/24");
    let mut lines = table.lines().map(str::trim).peekable();
    std::iter::from_fn(move || {
        let line = lines.next()?;
        Some((line, lines.peek().copied()))
    })
    .filter(|(_, next)| *next == Some("/32 host LOCAL"))
    .filter_map(|(line, _)| line.strip_prefix("|-- "))
    .filter(move |address| !address.starts_with(pods))
    .filter_map(|address| address.parse().ok())
    .filter(|address: &Ipv4Addr| !address.is_loopback() && *address != API_ADDRESS)
}

/// Renew the lease of the node and report whether the runtime works.
pub(super) async fn keep_alive(registry: Arc<Registry>, client: Client, name: String) {
    loop {
        let problems = match client.problems().await {
            Ok(problems) => problems.join("; "),
            Err(status) => format!(
                "the container runtime does not answer: {}",
                status.message()
            ),
        };
        let result: Result<(), Error> = blocking({
            let (registry, name) = (registry.clone(), name.clone());
            move || {
                let state = if problems.is_empty() {
                    Ok(())
                } else {
                    Err(problems.as_str())
                };
                set_ready(&registry, &name, state)?;
                renew_lease(&registry, &name)
            }
        })
        .await;
        if let Err(error) = result {
            warn!("cannot update the node: {error}");
        }
        sleep(HEARTBEAT).await;
    }
}

fn renew_lease(registry: &Registry, name: &str) -> Result<(), ApiError> {
    let scope = Scope {
        resource: &LEASES,
        namespace: Some(LEASE_NAMESPACE.to_owned()),
    };
    let now = precise_timestamp(OffsetDateTime::now_utc());
    let lease = json!({
        "metadata": {"name": name},
        "spec": {"holderIdentity": name, "leaseDurationSeconds": 40, "renewTime": now},
    });
    let validation = FieldValidation::Ignore;
    let patched = registry.patch(
        &scope,
        name,
        Part::Main,
        PatchType::Merge,
        &lease,
        validation,
    );
    match patched {
        Err(error) if error.code == 404 => registry.create(&scope, lease, validation).map(drop),
        other => other.map(drop),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_files_are_understood() {
        assert_eq!(
            total_memory("MemTotal:       16314396 kB\nMemFree: 1 kB\n"),
            16_314_396
        );
        assert_eq!(total_memory(""), 0);
        assert_eq!(
            os_name("ID=debian\nPRETTY_NAME=\"Debian 13\"\n"),
            "Debian 13"
        );
        assert_eq!(os_name(""), "Linux");
    }

    #[test]
    fn a_specific_address_is_used_as_it_is() {
        let configured = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 5));
        assert_eq!(address(configured), configured);
    }

    #[test]
    fn addresses_of_interfaces_are_found() {
        let table = |address: &str| {
            format!(
                "Main:\n  +-- 0.0.0.0/0 3 0 5\n     |-- 10.42.0.1\n        /32 host LOCAL\n     \
                 |-- 10.43.0.1\n        /32 host LOCAL\n     |-- 10.0.2.0\n        /24 link UNICAST\n     |-- 127.0.0.1\n        \
                 /32 host LOCAL\n     |-- {address}\n        /32 host LOCAL\n"
            )
        };
        let expected = Ipv4Addr::new(10, 0, 2, 15);
        assert_eq!(
            local_addresses(&table("10.0.2.15")).collect::<Vec<_>>(),
            [expected]
        );
        assert_eq!(local_addresses(&table("127.0.0.2")).next(), None);
        assert_eq!(local_addresses("").next(), None);
    }
}
