//! Finds what kubelik can leave behind on a host.

use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

use super::Settings;
use super::namespace::SCOPE;
use crate::api::service::API_ADDRESS;
use crate::files;

/// Where the network plugins remember each Pod, with the name of our network first.
const NETWORKS: &str = "/var/lib/cni/results";

/// Look for everything of the agent that a reset should have removed. The files of volumes, and what
/// the user keeps in the data directory, do not count.
pub fn residue(settings: &Settings) -> io::Result<Vec<String>> {
    let mut found = Vec::new();
    for directory in [
        settings.data_dir.join("agent"),
        settings.data_dir.join("runtime"),
        settings.state_dir.clone(),
    ] {
        if directory.exists() {
            found.push(format!("files in {}", directory.display()));
        }
    }
    let directories = [settings.data_dir.as_path(), settings.state_dir.as_path()];
    found.extend(processes(&directories));
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    for directory in directories {
        let points = files::mounts_below(&mounts, directory);
        // The data directory can be a disk of its own.
        found.extend(
            points
                .filter(|(point, _)| point != directory)
                .map(|(point, _)| format!("a mount at {}", point.display())),
        );
    }
    if settings.rootless {
        let output = Command::new("systemctl")
            .args(["--user", "is-active", SCOPE])
            .stdin(Stdio::null())
            .output();
        if output.is_ok_and(|output| output.stdout.trim_ascii() == b"active") {
            found.push(format!("the systemd unit {SCOPE}"));
        }
        return Ok(found);
    }
    let names = fs::read_dir(NETWORKS).into_iter().flatten().flatten();
    found.extend(names.filter_map(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        name.starts_with("kubelik-")
            .then(|| format!("the network of a pod in {NETWORKS}/{name}"))
    }));
    let table = fs::read_to_string("/proc/net/fib_trie").unwrap_or_default();
    found.extend(addresses(&table));
    if has_rules(settings)? {
        found.push("the firewall table \"ip kubelik\"".to_owned());
    }
    for path in ["kubepods.slice", "kubepods"] {
        let events = Path::new("/sys/fs/cgroup").join(path).join("cgroup.events");
        // Other distributions use the same group, and then it has processes.
        if fs::read_to_string(events).is_ok_and(|events| events.contains("populated 0")) {
            found.push(format!("the control group {path}"));
        }
    }
    Ok(found)
}

fn processes(directories: &[&Path]) -> Vec<String> {
    let entries = fs::read_dir("/proc").into_iter().flatten().flatten();
    entries
        .filter_map(|entry| {
            let process: u32 = entry.file_name().to_str()?.parse().ok()?;
            let program = fs::read_link(entry.path().join("exe")).ok()?;
            let is_own = directories
                .iter()
                .any(|directory| program.starts_with(directory));
            is_own.then(|| format!("the process {process} ({})", program.display()))
        })
        .collect()
}

/// Find the address of the API for Pods among those of the host. Other distributions do not give it
/// to the host, but they can use the same addresses for Pods.
fn addresses(table: &str) -> Option<String> {
    let mut lines = table
        .lines()
        .map(|line| line.trim().trim_start_matches("|-- "));
    let service = API_ADDRESS.to_string();
    let address = lines.find(|line| *line == service)?;
    Some(format!("the network address {address}"))
}

/// Ask the program from the payload, because the host can have none.
fn has_rules(settings: &Settings) -> io::Result<bool> {
    let tables = settings.payload.run("nft", &["list", "tables"]);
    let tables = tables
        .map_err(|error| io::Error::other(format!("cannot look for firewall rules: {error}")))?;
    Ok(tables.lines().any(|line| line == "table ip kubelik"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_of_kubelik_are_found() {
        let table = |address: &str| format!("Main:\n     |-- {address}\n        /32 host LOCAL\n");
        for address in ["192.168.1.2", "10.42.0.1", "10.43.0.10"] {
            assert_eq!(addresses(&table(address)), None);
        }
        assert!(addresses(&table("10.43.0.1")).is_some());
    }

    #[test]
    fn processes_are_found_by_their_program() {
        let own = std::env::current_exe().expect("path");
        let found = processes(&[own.parent().expect("directory")]);
        let own = format!("the process {} ", std::process::id());
        assert!(found.iter().any(|text| text.starts_with(&own)), "{found:?}");
        assert!(processes(&[Path::new("/missing")]).is_empty());
    }
}
