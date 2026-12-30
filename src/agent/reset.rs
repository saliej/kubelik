//! Removes everything that the agent created on this host.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tokio::sync::watch;
use tracing::warn;

use super::containerd::{Runtime, remove_cgroups};
use super::cri::{Client, POD_UID};
use super::namespace::SCOPE;
use super::{Error, Settings, VOLUMES, proxy, spec};
use crate::files::{remove_tree, unmount_own};

/// Directories that other software can use as well. They are only removed if they are empty.
const SHARED: [&str; 7] = [
    "/run/containerd/runc/k8s.io",
    "/run/containerd/runc",
    "/run/containerd/s",
    "/run/containerd",
    "/run/netns",
    "/var/lib/cni/results",
    "/var/lib/cni",
];

/// Remove all containers, images, and network settings, and the volumes if they should not stay. The
/// server must not run.
pub async fn reset(settings: &Settings, delete_volumes: bool) -> Result<(), Error> {
    let data = settings.data_dir.join("agent");
    let volumes = settings.data_dir.join(VOLUMES);
    if data.exists() {
        let runtime = Runtime::prepare(settings).await?;
        remove_pods(&runtime).await?;
        if let Some(namespace) = &runtime.namespace {
            let (namespace, directory, volumes) =
                (namespace.clone(), data.clone(), volumes.clone());
            tokio::task::spawn_blocking(move || {
                if delete_volumes {
                    namespace.remove(&volumes, &[])?;
                }
                namespace.remove(&directory, &[])
            })
            .await??;
            run("systemctl", &["--user", "--quiet", "stop", SCOPE])?;
        } else {
            if delete_volumes {
                remove_tree(&volumes)?;
            }
            remove_network(&runtime)?;
            unmount_own(&data)?;
            remove_tree(&data)?;
            remove_slices();
            for directory in SHARED {
                let _ = fs::remove_dir(directory);
            }
        }
    }
    // Only removes an empty directory.
    let _ = fs::remove_dir(&volumes);
    remove_tree(&settings.state_dir)?;
    remove_tree(&settings.data_dir.join("runtime"))?;
    Ok(())
}

/// Let containerd remove the Pods, because it knows everything that belongs to them.
async fn remove_pods(runtime: &Runtime) -> Result<(), Error> {
    let stopping = watch::Sender::new(false);
    let supervisor = tokio::spawn(runtime.clone().supervise(stopping.subscribe()));
    let client = Client::new(&runtime.socket());
    let result = async {
        runtime.wait_until_ready(&client).await?;
        for sandbox in client.sandboxes(None).await? {
            // This also stops its containers, without a delay.
            client.stop_sandbox(&sandbox.id).await?;
            client.remove_sandbox(&sandbox.id).await?;
            // The holder of the namespaces ends anyway, together with its control groups.
            if runtime.namespace.is_none()
                && let Some(uid) = sandbox.labels.get(POD_UID)
            {
                let systemd = runtime.uses_systemd();
                remove_cgroups(&spec::cgroups(uid, systemd), systemd).await;
            }
        }
        Ok(())
    };
    let result = result.await;
    stopping.send_replace(true);
    supervisor.await?;
    result
}

fn remove_network(runtime: &Runtime) -> io::Result<()> {
    proxy::remove_settings()?;
    let nft = runtime.program("nft");
    let nft = nft.to_string_lossy();
    let tables = output(&nft, &["list", "tables"])?;
    for (table, chains) in [
        ("ip kubelik", &[][..]),
        ("ip nat", &[]),
        ("ip cni_hostport", &["hostports", "hostip_hostports"]),
    ] {
        if !tables.lines().any(|line| line == format!("table {table}")) {
            continue;
        }
        let words: Vec<_> = table.split(' ').collect();
        let rules = output(&nft, &[&["list", "table"], &words[..]].concat())?;
        // Other software can use the same plugins.
        let is_unused = chains.iter().all(|chain| is_empty_chain(&rules, chain));
        // The plugins use iptables of the host, which leaves this table behind.
        let is_unused = is_unused && (table != "ip nat" || !rules.contains("chain "));
        if is_unused {
            run(&nft, &[&["delete", "table"], &words[..]].concat())?;
        }
    }
    Ok(())
}

/// Whether a chain in the output of `nft list table` has no rules.
fn is_empty_chain(table: &str, chain: &str) -> bool {
    let start = format!("chain {chain} {{");
    let mut lines = table.lines().map(str::trim);
    if !lines.any(|line| line == start) {
        return true;
    }
    lines
        .take_while(|line| *line != "}")
        .all(|line| line.is_empty() || line.starts_with("comment "))
}

/// Remove the parents of the control groups of Pods, unless other Pods use them.
fn remove_slices() {
    let parent = PathBuf::from("/sys/fs/cgroup/kubepods.slice");
    for (path, name) in [
        (
            parent.join("kubepods-besteffort.slice"),
            "kubepods-besteffort.slice",
        ),
        (
            parent.join("kubepods-burstable.slice"),
            "kubepods-burstable.slice",
        ),
        (parent, "kubepods.slice"),
    ] {
        let Ok(mut entries) = fs::read_dir(&path) else {
            continue;
        };
        let has_children = entries.any(|entry| entry.is_ok_and(|entry| entry.path().is_dir()));
        if !has_children && let Err(error) = run("systemctl", &["--quiet", "stop", name]) {
            warn!("cannot remove {name}: {error}");
        }
    }
    // Without systemd.
    for name in ["kubepods/besteffort", "kubepods/burstable", "kubepods"] {
        let _ = fs::remove_dir(Path::new("/sys/fs/cgroup").join(name));
    }
}

fn run(program: &str, arguments: &[&str]) -> io::Result<()> {
    output(program, arguments).map(drop)
}

fn output(program: &str, arguments: &[&str]) -> io::Result<String> {
    let output = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| io::Error::other(format!("{program}: {error}")))?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("{program}: {}", message.trim())));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chains_with_rules_are_recognized() {
        let table = "table ip cni_hostport {\n\tchain hostports {\n\t\tcomment \"x\"\n\t}\n\n\t\
                     chain hostip_hostports {\n\t\ttcp dport 80 dnat to 10.42.0.2:80\n\t}\n}\n";
        assert!(is_empty_chain(table, "hostports"));
        assert!(!is_empty_chain(table, "hostip_hostports"));
        assert!(is_empty_chain(table, "missing"));
    }
}
