//! The containerd process.

use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process};
use serde_json::json;
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use tracing::{error, info, warn};

use super::cri::Client;
use super::namespace::Namespace;
use super::{Error, Settings, stopped};
use crate::files;

/// The image that holds the namespaces of a Pod, see `scripts/build-payload.sh`.
const PAUSE_IMAGE: &str = "registry.k8s.io/pause:3.10.1";
const START_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const RESTART_DELAY: Duration = Duration::from_secs(5);
/// The network interface of the host that connects the Pods.
pub(super) const BRIDGE: &str = "knx0";
/// Addresses of the Pods. This cannot be configured yet.
pub(super) const POD_NETWORK: &str = "10.42.0.0/24";

/// Where the runtime keeps its files.
#[derive(Clone)]
pub(super) struct Runtime {
    /// Programs and images from the payload.
    pub(super) programs: PathBuf,
    /// Images, containers, and logs.
    pub(super) data: PathBuf,
    /// Sockets, mounts, and address assignments, which do not survive a reboot.
    pub(super) state: PathBuf,
    /// Set if a regular user runs the containers.
    pub(super) namespace: Option<Namespace>,
}

impl Runtime {
    /// Create the files, namespaces, and rules that containerd needs.
    pub(super) async fn prepare(settings: &Settings) -> Result<Self, Error> {
        let (payload, parent) = (settings.payload, settings.data_dir.join("runtime"));
        let programs = tokio::task::spawn_blocking(move || payload.extract(&parent)).await??;
        let data = settings.data_dir.join("agent");
        let namespace = settings.rootless.then(|| Namespace {
            state: settings.state_dir.clone(),
            data: data.clone(),
            slirp: programs.join("bin/slirp4netns"),
        });
        let runtime = Self {
            programs,
            data,
            state: settings.state_dir.clone(),
            namespace,
        };
        runtime.configure()?;
        if let Some(namespace) = &runtime.namespace {
            // Connections to the host leave the namespace, and therefore need no rules.
            namespace.ensure().await?;
        } else if let Err(error) = runtime.configure_firewall() {
            warn!("cannot configure the firewall: {error}");
        }
        Ok(runtime)
    }

    pub(super) fn socket(&self) -> PathBuf {
        self.state.join("containerd.sock")
    }

    pub(super) fn program(&self, name: &str) -> PathBuf {
        self.programs.join("bin").join(name)
    }

    fn command(&self, name: &str) -> Command {
        self.with_path(Command::new(self.program(name)))
    }

    fn with_path(&self, mut command: Command) -> Command {
        let path = std::env::var("PATH").unwrap_or_default();
        // containerd looks for its shim and runc here, and network plugins for nft.
        let path = format!("{}:{path}", self.programs.join("bin").display());
        command.env("PATH", path).stdin(Stdio::null());
        command
    }

    /// Whether systemd manages the control groups of containers.
    pub(super) fn uses_systemd(&self) -> bool {
        self.namespace.is_none() && Path::new("/run/systemd/system").is_dir()
    }

    /// Write the configuration of containerd and of the Pod network.
    fn configure(&self) -> io::Result<()> {
        for directory in [&self.data, &self.state] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o711)
                .create(directory)?;
        }
        let networks = self.data.join("cni");
        fs::create_dir_all(&networks)?;
        let network = network_config(&self.state);
        files::write_atomically(
            &networks.join("10-konex.conflist"),
            network.as_bytes(),
            0o600,
        )?;
        let config = self.config(self.uses_systemd());
        files::write_atomically(&self.data.join("config.toml"), config.as_bytes(), 0o600)
    }

    /// Let Pods reach each other through ports of the host. They share a bridge, so that replies would
    /// otherwise go directly to the client, which does not expect them from there.
    fn configure_firewall(&self) -> io::Result<()> {
        // The first lines remove the rules of an earlier start.
        let rules = format!(
            "add table ip konex
delete table ip konex
table ip konex {{
    chain postrouting {{
        type nat hook postrouting priority srcnat
        ip saddr {POD_NETWORK} ip daddr {POD_NETWORK} ct status dnat masquerade
    }}
}}
"
        );
        let file = self.state.join("rules.nft");
        fs::write(&file, rules)?;
        let output = std::process::Command::new(self.program("nft"))
            .arg("-f")
            .arg(&file)
            .stdin(Stdio::null())
            .output()?;
        if output.status.success() {
            return Ok(());
        }
        let message = String::from_utf8_lossy(&output.stderr);
        Err(io::Error::other(format!("nft: {}", message.trim())))
    }

    fn config(&self, systemd: bool) -> String {
        // These need privileges on the host.
        let restrictions = if self.namespace.is_some() {
            "[plugins.\"io.containerd.cri.v1.runtime\"]\n\
             disable_apparmor = true\n\
             restrict_oom_score_adj = true\n"
        } else {
            ""
        };
        // JSON strings are valid TOML strings.
        let path = |path: PathBuf| json!(path.display().to_string());
        format!(
            r#"version = 3
root = {root}
state = {state}

[grpc]
address = {socket}

[plugins."io.containerd.cri.v1.images".pinned_images]
sandbox = "{PAUSE_IMAGE}"

{restrictions}
[plugins."io.containerd.cri.v1.runtime".cni]
bin_dirs = [{programs}]
conf_dir = {networks}

[plugins."io.containerd.cri.v1.runtime".containerd.runtimes.runc]
runtime_type = "io.containerd.runc.v2"

[plugins."io.containerd.cri.v1.runtime".containerd.runtimes.runc.options]
BinaryName = {runc}
SystemdCgroup = {systemd}

[plugins."io.containerd.internal.v1.opt"]
path = {opt}

[plugins."io.containerd.nri.v1.nri"]
disable = true
"#,
            root = path(self.data.join("root")),
            state = path(self.state.join("state")),
            socket = path(self.socket()),
            programs = path(self.programs.join("bin")),
            networks = path(self.data.join("cni")),
            runc = path(self.program("runc")),
            opt = path(self.data.join("opt")),
        )
    }

    /// Keep containerd running until the server stops. Containers continue without it.
    pub(super) async fn supervise(self, mut stopping: watch::Receiver<bool>) {
        loop {
            self.stop_leftovers().await;
            if let Some(namespace) = &self.namespace
                && let Err(error) = namespace.ensure().await
            {
                error!("{error}");
            }
            match self.spawn() {
                Ok(mut child) => {
                    tokio::select! {
                        status = child.wait() => match status {
                            Ok(status) => error!("containerd exited with {status}"),
                            Err(error) => error!("cannot wait for containerd: {error}"),
                        },
                        () = stopped(&mut stopping) => {
                            stop(child).await;
                            return;
                        }
                    }
                }
                Err(error) => error!("cannot start containerd: {error}"),
            }
            tokio::select! {
                () = sleep(RESTART_DELAY) => {}
                () = stopped(&mut stopping) => return,
            }
        }
    }

    fn spawn(&self) -> io::Result<Child> {
        let log = fs::File::create(self.data.join("containerd.log"))?;
        let program = self.program("containerd");
        let mut command = match &self.namespace {
            Some(namespace) => namespace.command(&program)?,
            None => std::process::Command::new(program),
        };
        // Ctrl+C in a terminal is only meant for the server.
        command.process_group(0);
        self.with_path(command.into())
            .arg("--config")
            .arg(self.data.join("config.toml"))
            .arg("--log-level")
            .arg("warn")
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
    }

    /// Stop a containerd that a crashed server left behind. It would block the new one.
    async fn stop_leftovers(&self) {
        // Earlier versions of the runtime are in other directories next to this one.
        let Some(versions) = self.programs.parent() else {
            return;
        };
        for _ in 0..100 {
            let leftovers = processes(versions, "containerd");
            if leftovers.is_empty() {
                return;
            }
            for process in leftovers {
                info!("stopping containerd of an earlier server");
                let _ = kill_process(process, Signal::TERM);
            }
            sleep(Duration::from_millis(100)).await;
        }
        warn!("containerd of an earlier server does not stop");
    }

    /// Wait until containerd answers. Returns its name and version.
    pub(super) async fn wait_until_ready(&self, client: &Client) -> Result<String, String> {
        let attempts = async {
            loop {
                if let Ok(version) = client.version().await {
                    return version;
                }
                sleep(Duration::from_millis(100)).await;
            }
        };
        timeout(START_TIMEOUT, attempts).await.map_err(|_| {
            let log = self.data.join("containerd.log");
            format!("containerd does not start; see {}", log.display())
        })
    }

    /// Load images from archives: the one in the payload, and those that the user provides.
    pub(super) async fn import_images(&self, provided: &Path) -> io::Result<()> {
        for directory in [&self.programs.join("images"), provided] {
            let entries = match fs::read_dir(directory) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            for entry in entries {
                let path = entry?.path();
                if path.extension().is_none_or(|extension| extension != "tar") {
                    continue;
                }
                let output = self
                    .command("ctr")
                    .arg("--address")
                    .arg(self.socket())
                    .args(["--namespace", "k8s.io", "images", "import"])
                    .arg(&path)
                    .output()
                    .await?;
                if output.status.success() {
                    info!("imported images from {}", path.display());
                } else {
                    let message = String::from_utf8_lossy(&output.stderr);
                    error!("cannot import {}: {}", path.display(), message.trim());
                }
            }
        }
        Ok(())
    }
}

async fn stop(mut child: Child) {
    let process = child.id().and_then(|id| i32::try_from(id).ok());
    if let Some(process) = process.and_then(Pid::from_raw) {
        let _ = kill_process(process, Signal::TERM);
    }
    if timeout(STOP_TIMEOUT, child.wait()).await.is_err() {
        warn!("containerd does not stop; killing it");
        let _ = child.kill().await;
    }
}

/// Find processes that run a program with this name below a directory.
fn processes(directory: &Path, name: &str) -> Vec<Pid> {
    let entries = fs::read_dir("/proc").into_iter().flatten().flatten();
    entries
        .filter_map(|entry| {
            let process = entry.file_name().to_str()?.parse().ok()?;
            let program = fs::read_link(entry.path().join("exe")).ok()?;
            // The kernel appends this if the file was removed.
            let file = program
                .file_name()?
                .to_str()?
                .trim_end_matches(" (deleted)")
                .to_owned();
            (program.starts_with(directory) && file == name).then(|| Pid::from_raw(process))?
        })
        .collect()
}

/// Remove the control groups of a Pod. containerd only removes those of the containers.
pub(super) async fn remove_cgroups(cgroups: &[String], systemd: bool) {
    if systemd {
        // This fails for those that do not exist, which are most of them.
        let result = Command::new("systemctl")
            .arg("stop")
            .args(cgroups)
            .stdin(Stdio::null())
            .output()
            .await;
        if let Err(error) = result {
            warn!("cannot run systemctl: {error}");
        }
        return;
    }
    for cgroup in cgroups {
        let path = Path::new("/sys/fs/cgroup").join(cgroup.trim_start_matches('/'));
        match fs::remove_dir(&path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                warn!("cannot remove {}: {error}", path.display());
            }
            _ => {}
        }
    }
}

/// Connect Pods to a bridge on the host.
fn network_config(state: &Path) -> String {
    json!({
        "cniVersion": "1.0.0",
        "name": "konex",
        "plugins": [
            {
                "type": "bridge",
                "bridge": BRIDGE,
                "isGateway": true,
                "hairpinMode": true,
                "ipMasq": true,
                "ipMasqBackend": "nftables",
                "ipam": {
                    "type": "host-local",
                    "dataDir": state.join("addresses"),
                    "ranges": [[{"subnet": POD_NETWORK}]],
                    "routes": [{"dst": "0.0.0.0/0"}],
                },
            },
            {
                "type": "portmap",
                "backend": "nftables",
                "snat": true,
                "capabilities": {"portMappings": true},
            },
        ],
    })
    .to_string()
}
