//! The containerd process.

use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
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
use super::stopped;
use crate::files;

/// The image that holds the namespaces of a Pod, see `scripts/build-payload.sh`.
const PAUSE_IMAGE: &str = "registry.k8s.io/pause:3.10.1";
const START_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
const RESTART_DELAY: Duration = Duration::from_secs(5);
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
}

impl Runtime {
    pub(super) fn socket(&self) -> PathBuf {
        self.state.join("containerd.sock")
    }

    fn program(&self, name: &str) -> PathBuf {
        self.programs.join("bin").join(name)
    }

    fn command(&self, name: &str) -> Command {
        let mut command = Command::new(self.program(name));
        let path = std::env::var("PATH").unwrap_or_default();
        // containerd looks for its shim and runc here, and network plugins for nft.
        let path = format!("{}:{path}", self.programs.join("bin").display());
        command.env("PATH", path).stdin(Stdio::null());
        command
    }

    /// Write the configuration of containerd and of the Pod network.
    pub(super) fn configure(&self) -> io::Result<()> {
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
        let config = self.config(uses_systemd());
        files::write_atomically(&self.data.join("config.toml"), config.as_bytes(), 0o600)
    }

    fn config(&self, systemd: bool) -> String {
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
        self.command("containerd")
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

/// Whether systemd manages the control groups of this host.
pub(super) fn uses_systemd() -> bool {
    Path::new("/run/systemd/system").is_dir()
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
                "bridge": "knx0",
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
