//! The namespaces in which a regular user can run containers.
//!
//! Two processes keep them alive, so that containers continue while the server restarts: the holder
//! has the namespaces, and the keeper outside of them provides its network. Both are in a scope of
//! the systemd user manager, whose control group contains all containers.
//!
//! Namespaces can only be changed by processes with a single thread. Therefore everything here that
//! changes them runs as a new process, with a hidden subcommand of `kbk`.

use std::fs;
use std::io::{self, BufRead, BufReader, IoSlice, IoSliceMut, Read, Write};
use std::mem::MaybeUninit;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt, chown, lchown};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use clap::Subcommand;
use rustix::mount::{
    MountFlags, MountPropagationFlags, UnmountFlags, mount, mount_bind, mount_bind_recursive,
    mount_change, unmount,
};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use rustix::process::{Pid, PidfdFlags, pidfd_open};
use rustix::thread::{
    ThreadNameSpaceType, UnshareFlags, move_into_thread_name_spaces, unshare_unsafe,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpStream, UnixStream};
use tokio::time::timeout;
use tracing::{info, warn};

use super::proxy::{self, Rules};
use super::{Error, sub_path};
use crate::files;
use crate::tree;

pub(super) const SCOPE: &str = "kubelik-pods.scope";
/// Connects the namespace to the host. The default of slirp4netns is also the network of virtual
/// machines in QEMU and VirtualBox, where it would hide the address of the host.
const NETWORK: &str = "10.41.0.0/24";
/// The address of the namespace, which slirp4netns selects.
pub(super) const ADDRESS: Ipv4Addr = Ipv4Addr::new(10, 41, 0, 100);
/// slirp4netns answers DNS requests at this address with the resolver of the host.
pub(super) const RESOLVER: &str = "10.41.0.3";
const START_TIMEOUT: Duration = Duration::from_secs(30);
const NETWORK_TIMEOUT: Duration = Duration::from_secs(5);
const CGROUPS: &str = "/sys/fs/cgroup";

/// Steps that run as separate processes. They are not meant for users.
#[derive(Debug, Subcommand)]
pub enum Internal {
    /// Keep namespaces alive and connect them to the network of the host
    Keep {
        state: PathBuf,
        data: PathBuf,
        slirp: PathBuf,
    },
    /// Create namespaces and wait
    Hold { state: PathBuf, data: PathBuf },
    /// Run a program in the namespaces of a process
    Exec {
        process: i32,
        /// Move to this control group first
        cgroup: PathBuf,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<PathBuf>,
    },
    /// Connect standard input, which must be a socket, to an address in the namespaces of a process
    Connect { process: i32, address: SocketAddr },
    /// Listen at an address in the namespaces of a process, and pass the socket on through standard
    /// input
    Listen { process: i32, address: SocketAddr },
    /// Replace the rules for Services in the namespaces of a process
    Rules {
        process: i32,
        nft: PathBuf,
        rules: PathBuf,
    },
    /// Remove a directory and control groups in the namespaces of a process
    Remove {
        process: i32,
        directory: PathBuf,
        cgroups: Vec<PathBuf>,
    },
    /// Change the group of a directory and its contents in the namespaces of a process
    Give {
        process: i32,
        directory: PathBuf,
        group: u32,
    },
    /// Give a group access to a directory in the namespaces of a process
    Share {
        process: i32,
        directory: PathBuf,
        group: u32,
    },
    /// Give a group access to everything in a directory in the namespaces of a process
    GiveAccess {
        process: i32,
        directory: PathBuf,
        group: u32,
        /// Do nothing if the directory already belongs to the group
        #[arg(long)]
        only_mismatch: bool,
    },
    /// Print how many bytes and files a directory takes in the namespaces of a process
    DiskUsage { process: i32, directory: PathBuf },
    /// Mount a volume in memory in the namespaces of a process
    Memory {
        process: i32,
        directory: PathBuf,
        size: u64,
        group: Option<u32>,
    },
    /// Mount a part of a volume in the namespaces of a process
    SubPath {
        process: i32,
        volume: PathBuf,
        target: PathBuf,
        #[arg(allow_hyphen_values = true)]
        path: PathBuf,
    },
}

/// Run a step. The process must not have other threads.
pub fn run(step: Internal) -> io::Result<()> {
    match step {
        Internal::Keep { state, data, slirp } => keep(&state, &data, &slirp),
        Internal::Hold { state, data } => hold(&state, &data),
        Internal::Exec {
            process,
            cgroup,
            command,
        } => {
            fs::write(cgroup.join("cgroup.procs"), "0")?;
            enter(process)?;
            let (program, arguments) = command
                .split_first()
                .ok_or_else(|| io::Error::other("no command"))?;
            Err(Command::new(program).args(arguments).exec())
        }
        Internal::Connect { process, address } => {
            enter(process)?;
            connect(address)
        }
        Internal::Listen { process, address } => {
            enter(process)?;
            let listener = TcpListener::bind(address)?;
            let socket = [listener.as_fd()];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut control = SendAncillaryBuffer::new(&mut space);
            control.push(SendAncillaryMessage::ScmRights(&socket));
            let data = [IoSlice::new(b"1")];
            sendmsg(io::stdin(), &data, &mut control, SendFlags::empty())?;
            Ok(())
        }
        Internal::Rules {
            process,
            nft,
            rules,
        } => {
            let rules = proxy::read(&rules)?;
            enter(process)?;
            rules.apply(&nft)
        }
        Internal::Remove {
            process,
            directory,
            cgroups,
        } => {
            enter(process)?;
            for cgroup in cgroups {
                ignore_missing(fs::remove_dir(Path::new(CGROUPS).join(cgroup)))?;
            }
            files::unmount_own(&directory)?;
            files::remove_tree(&directory)
        }
        Internal::Give {
            process,
            directory,
            group,
        } => {
            enter(process)?;
            give(&directory, group)
        }
        Internal::Share {
            process,
            directory,
            group,
        } => {
            enter(process)?;
            share(&directory, Some(group))
        }
        Internal::GiveAccess {
            process,
            directory,
            group,
            only_mismatch,
        } => {
            enter(process)?;
            tree::give_access(&directory, group, only_mismatch)
        }
        Internal::DiskUsage { process, directory } => {
            enter(process)?;
            let size = tree::disk_usage(&directory)?;
            let output = format!("{} {}", size.bytes, size.files);
            io::stdout().write_all(output.as_bytes())
        }
        Internal::Memory {
            process,
            directory,
            size,
            group,
        } => {
            enter(process)?;
            share_memory(&directory, size, group)
        }
        Internal::SubPath {
            process,
            volume,
            target,
            path,
        } => {
            enter(process)?;
            sub_path::bind(&volume, &path, &target)
        }
    }
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Let containers with any user write to a directory. New files get its group.
pub(super) fn share(directory: &Path, group: Option<u32>) -> io::Result<()> {
    chown(directory, None, group)?;
    let mode = if group.is_some() { 0o2777 } else { 0o777 };
    fs::set_permissions(directory, fs::Permissions::from_mode(mode))
}

/// Like [`share`], but the contents of the directory are in memory. Without an effect if it already
/// has such contents, because containers can have changed the permissions.
pub(super) fn share_memory(directory: &Path, size: u64, group: Option<u32>) -> io::Result<()> {
    if files::mount_memory(directory, size)? {
        share(directory, group).inspect_err(|_| {
            // The next attempt must not take it for complete.
            let _ = files::unmount_own(directory);
        })?;
    }
    Ok(())
}

/// Pass on data between standard input and an address until both sides are finished. The first byte
/// tells the other side that there is a connection.
fn connect(address: SocketAddr) -> io::Result<()> {
    let socket = io::stdin().as_fd().try_clone_to_owned()?;
    let socket = std::os::unix::net::UnixStream::from(socket);
    socket.set_nonblocking(true)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?
        .block_on(async {
            let mut socket = UnixStream::from_std(socket)?;
            let mut stream = TcpStream::connect(address).await?;
            socket.write_all(b"1").await?;
            copy_bidirectional(&mut socket, &mut stream).await?;
            Ok(())
        })
}

/// Change the group of a directory and everything in it, without following links.
pub(super) fn give(directory: &Path, group: u32) -> io::Result<()> {
    lchown(directory, None, Some(group))?;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            give(&entry.path(), group)?;
        } else {
            lchown(entry.path(), None, Some(group))?;
        }
    }
    Ok(())
}

/// Move this process into the namespaces of another one.
fn enter(process: i32) -> io::Result<()> {
    let pid = Pid::from_raw(process).ok_or(io::ErrorKind::InvalidInput)?;
    let handle = pidfd_open(pid, PidfdFlags::empty())?;
    let mut types = ThreadNameSpaceType::USER
        | ThreadNameSpaceType::MOUNT
        | ThreadNameSpaceType::NETWORK
        | ThreadNameSpaceType::CONTROL_GROUP;
    // Older versions did not create these, and nobody can join the ones of the host.
    for (name, kind) in [
        ("uts", ThreadNameSpaceType::HOST_NAME_AND_NIS_DOMAIN_NAME),
        ("ipc", ThreadNameSpaceType::INTER_PROCESS_COMMUNICATION),
    ] {
        let of = |process: &str| fs::read_link(format!("/proc/{process}/ns/{name}"));
        if of(&process.to_string())? != of("self")? {
            types |= kind;
        }
    }
    Ok(move_into_thread_name_spaces(handle.as_fd(), types)?)
}

/// Describes the holder in a file, for servers that start later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Holder {
    process: i32,
    /// Another process can get the same ID later, but not with the same start time.
    start: u64,
    /// The control group for processes that are not in containers, as seen from the host.
    cgroup: PathBuf,
}

/// A port of the host that belongs to a Pod.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Port {
    pub(super) protocol: String,
    pub(super) address: String,
    pub(super) number: i32,
    /// The port in the namespace if it is another one.
    #[serde(default)]
    pub(super) target: Option<i32>,
}

/// The namespaces of this user.
#[derive(Debug, Clone)]
pub(super) struct Namespace {
    pub(super) state: PathBuf,
    pub(super) data: PathBuf,
    pub(super) slirp: PathBuf,
}

impl Namespace {
    fn holder(&self) -> Option<Holder> {
        let contents = fs::read(self.state.join("namespace.json")).ok()?;
        let holder: Holder = serde_json::from_slice(&contents).ok()?;
        (start_time(holder.process)? == holder.start).then_some(holder)
    }

    fn running(&self) -> io::Result<Holder> {
        self.holder()
            .ok_or_else(|| io::Error::other("the namespaces for containers do not exist"))
    }

    /// Create the namespaces unless an earlier server did. Returns whether they are new.
    pub(super) async fn ensure(&self) -> Result<bool, Error> {
        if self.holder().is_some() {
            return Ok(false);
        }
        check_requirements()?;
        // Without their namespaces, remaining containers are useless.
        let _ = tokio::process::Command::new("systemctl")
            .args(["--user", "--quiet", "stop", SCOPE])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        // When the user session ends, the server stops the containers before systemd does.
        let options = ["--unit", SCOPE, "--property=Before=kubelik.service"];
        let mut keeper = tokio::process::Command::from(scope(&options, true))
            .arg(this_program())
            .args(["internal", "keep"])
            .args([&self.state, &self.data, &self.slirp])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()?;
        let mut output = keeper.stdout.take().ok_or("no output")?;
        let mut ready = [0; 1];
        let ready = timeout(START_TIMEOUT, output.read_exact(&mut ready));
        if !matches!(ready.await, Ok(Ok(_))) {
            let _ = keeper.start_kill();
            let _ = keeper.wait().await;
            return Err(
                "cannot create the namespaces for containers; see the messages above".into(),
            );
        }
        info!("created the namespaces for containers");
        tokio::spawn(async move {
            if let Ok(status) = keeper.wait().await {
                warn!("the namespaces for containers are gone: {status}");
            }
        });
        Ok(true)
    }

    /// Prepare to run a program next to the containers. It keeps the process ID of the command.
    pub(super) fn command(&self, program: &Path) -> io::Result<Command> {
        let holder = self.running()?;
        // Moving to the control group of the containers is only allowed from one that belongs to the
        // user manager, which is not the case for a server in a login session.
        let mut command = scope(&[], false);
        command
            .arg(this_program())
            .args(["internal", "exec", &holder.process.to_string()])
            .arg(holder.cgroup)
            .arg("--")
            .arg(program);
        Ok(command)
    }

    /// A command that connects its standard input to an address in the namespaces.
    pub(super) fn connect(&self, address: SocketAddr) -> io::Result<Command> {
        let mut command = Command::new(this_program());
        command
            .args(["internal", "connect"])
            .arg(self.running()?.process.to_string())
            .arg(address.to_string());
        Ok(command)
    }

    /// Remove files that can belong to users of containers.
    pub(super) fn remove(&self, directory: &Path, cgroups: &[String]) -> io::Result<()> {
        let cgroups = cgroups.iter().map(|cgroup| cgroup.trim_start_matches('/'));
        self.step(|command, process| {
            command
                .args(["remove", process])
                .arg(directory)
                .args(cgroups);
        })
    }

    /// Like [`share`], but with a group of the containers.
    pub(super) fn share(&self, directory: &Path, group: u32) -> io::Result<()> {
        self.step(|command, process| {
            command
                .args(["share", process])
                .arg(directory)
                .arg(group.to_string());
        })
    }

    /// Like [`share_memory`], but visible for the containers, and with one of their groups.
    pub(super) fn share_memory(
        &self,
        directory: &Path,
        size: u64,
        group: Option<u32>,
    ) -> io::Result<()> {
        self.step(|command, process| {
            command
                .args(["memory", process])
                .arg(directory)
                .arg(size.to_string())
                .args(group.map(|group| group.to_string()));
        })
    }

    /// Like [`sub_path::bind`], but visible for the containers.
    pub(super) fn bind(&self, volume: &Path, path: &Path, target: &Path) -> io::Result<()> {
        self.step(|command, process| {
            command.args(["sub-path", process]);
            command.args([volume, target, path]);
        })
    }

    /// Like [`give`], but with a group of the containers.
    pub(super) fn give(&self, directory: &Path, group: u32) -> io::Result<()> {
        self.step(|command, process| {
            command
                .args(["give", process])
                .arg(directory)
                .arg(group.to_string());
        })
    }

    /// Like [`tree::give_access`], but with a group of the containers.
    pub(super) fn give_access(
        &self,
        directory: &Path,
        group: u32,
        only_mismatch: bool,
    ) -> io::Result<()> {
        self.step(|command, process| {
            command
                .args(["give-access", process])
                .arg(directory)
                .arg(group.to_string())
                .args(only_mismatch.then_some("--only-mismatch"));
        })
    }

    /// Like [`tree::disk_usage`], but also for files that only containers can read.
    pub(super) fn disk_usage(&self, directory: &Path) -> io::Result<tree::Size> {
        let output = self.query(|command, process| {
            command.args(["disk-usage", process]).arg(directory);
        })?;
        let parse = |text: &str| text.trim().parse().map_err(io::Error::other);
        let (bytes, files) = output.split_once(' ').ok_or(io::ErrorKind::InvalidData)?;
        Ok(tree::Size {
            bytes: parse(bytes)?,
            files: parse(files)?,
        })
    }

    /// Forward ports of the host to the same ports in the namespace.
    pub(super) async fn open_ports(&self, ports: &[Port]) -> io::Result<()> {
        // A crashed server can have left them open.
        self.close_ports(ports).await?;
        for port in ports {
            self.open_port(port).await?;
        }
        Ok(())
    }

    pub(super) async fn open_port(&self, port: &Port) -> io::Result<()> {
        let arguments = json!({
            "proto": port.protocol,
            "host_addr": port.address,
            "host_port": port.number,
            "guest_addr": ADDRESS.to_string(),
            "guest_port": port.target.unwrap_or(port.number),
        });
        let request = json!({"execute": "add_hostfwd", "arguments": arguments});
        self.network(&request).await.map_err(|error| {
            let Port {
                protocol, number, ..
            } = port;
            io::Error::other(format!("cannot use host port {number}/{protocol}: {error}"))
        })?;
        Ok(())
    }

    /// Select the ports that are still open.
    pub(super) async fn present_ports(&self, mut ports: Vec<Port>) -> io::Result<Vec<Port>> {
        if !ports.is_empty() {
            let entries = self.forwarded_ports().await?;
            ports.retain(|port| {
                let target = port.target.unwrap_or(port.number);
                let mut entries = entries.iter();
                entries.any(|entry| is_entry(entry, port) && entry["guest_port"] == target)
            });
        }
        Ok(ports)
    }

    async fn forwarded_ports(&self) -> io::Result<Vec<Value>> {
        let mut list = self.network(&json!({"execute": "list_hostfwd"})).await?;
        match list["entries"].take() {
            Value::Array(entries) => Ok(entries),
            _ => Err(io::Error::other("slirp4netns sent no list")),
        }
    }

    pub(super) async fn close_ports(&self, ports: &[Port]) -> io::Result<()> {
        if ports.is_empty() {
            return Ok(());
        }
        for entry in self.forwarded_ports().await? {
            if ports.iter().any(|port| is_entry(&entry, port)) {
                let arguments = json!({"id": entry["id"]});
                self.network(&json!({"execute": "remove_hostfwd", "arguments": arguments}))
                    .await?;
            }
        }
        Ok(())
    }

    /// Replace the rules for Services.
    pub(super) fn apply_rules(&self, nft: &Path, rules: &Rules) -> io::Result<()> {
        let file = self.state.join("rules.json");
        files::write_atomically(&file, &serde_json::to_vec(rules)?, 0o600)?;
        self.step(|command, process| {
            command.args(["rules", process]).args([nft, &file]);
        })
    }

    /// Listen at an address in the namespaces. A socket stays where it was created, so that this
    /// process can use it like its own ones.
    pub(super) fn listen(&self, address: SocketAddr) -> io::Result<TcpListener> {
        let (own, other) = std::os::unix::net::UnixStream::pair()?;
        let output = Command::new(this_program())
            .args(["internal", "listen"])
            .arg(self.running()?.process.to_string())
            .arg(address.to_string())
            .stdin(OwnedFd::from(other))
            .output()?;
        if !output.status.success() {
            let message = String::from_utf8_lossy(&output.stderr);
            let message = format!("cannot listen on {address}: {}", message.trim());
            return Err(io::Error::other(message));
        }
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let mut data = [0];
        let mut buffers = [IoSliceMut::new(&mut data)];
        recvmsg(&own, &mut buffers, &mut control, RecvFlags::CMSG_CLOEXEC)?;
        let received = control.drain().find_map(|message| match message {
            RecvAncillaryMessage::ScmRights(mut sockets) => sockets.next(),
            _ => None,
        });
        received
            .map(TcpListener::from)
            .ok_or_else(|| io::Error::other("no socket arrived"))
    }

    /// Send a request to slirp4netns, which answers one for each connection.
    async fn network(&self, request: &Value) -> io::Result<Value> {
        let exchange = async {
            let mut stream = UnixStream::connect(self.state.join("network.sock")).await?;
            stream.write_all(request.to_string().as_bytes()).await?;
            stream.shutdown().await?;
            let mut response = Vec::new();
            stream.read_to_end(&mut response).await?;
            io::Result::Ok(response)
        };
        let response = timeout(NETWORK_TIMEOUT, exchange).await??;
        let response: Value = serde_json::from_slice(&response)?;
        match response["error"]["desc"].as_str() {
            Some(message) => Err(io::Error::other(message.to_owned())),
            None => Ok(response),
        }
    }

    fn step(&self, arguments: impl FnOnce(&mut Command, &str)) -> io::Result<()> {
        self.query(arguments).map(drop)
    }

    /// Run a step and return its output.
    fn query(&self, arguments: impl FnOnce(&mut Command, &str)) -> io::Result<String> {
        let mut command = Command::new(this_program());
        command.arg("internal");
        arguments(&mut command, &self.running()?.process.to_string());
        succeed(&mut command)
    }
}

/// Whether an entry in the list of slirp4netns describes this port.
fn is_entry(entry: &Value, port: &Port) -> bool {
    entry["proto"] == port.protocol.as_str()
        && entry["host_addr"] == port.address.as_str()
        && entry["host_port"] == port.number
}

/// A path to this program that works in other processes, even after an update of the file.
fn this_program() -> String {
    format!("/proc/{}/exe", std::process::id())
}

/// Run a command in a new scope of the systemd user manager.
fn scope(options: &[&str], delegate: bool) -> Command {
    let mut command = Command::new("systemd-run");
    command
        .args(["--user", "--scope", "--quiet", "--collect"])
        .args(options);
    if delegate {
        command.arg("--property=Delegate=yes");
    }
    command.arg("--");
    // Ctrl+C in a terminal is only meant for the server.
    command.process_group(0);
    command
}

/// Run a command and return its output. Turns its failure into an error.
fn succeed(command: &mut Command) -> io::Result<String> {
    let output = command.stdin(Stdio::null()).output()?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let message = String::from_utf8_lossy(&output.stderr);
    let program = command.get_program().display();
    Err(io::Error::other(format!("{program}: {}", message.trim())))
}

/// Explain what the administrator has to install or configure.
pub(crate) fn check_requirements() -> Result<(), Error> {
    for program in ["newuidmap", "newgidmap"] {
        if !is_installed(program) {
            let message = "is not installed; it is part of the package uidmap or shadow";
            return Err(format!("{program} {message}").into());
        }
    }
    if !is_installed("systemd-run") {
        return Err("systemd is not installed".into());
    }
    let (user, name) = user()?;
    for file in ["/etc/subuid", "/etc/subgid"] {
        let ranges = fs::read_to_string(file).unwrap_or_default();
        if subordinate_ids(&ranges, user, &name).is_empty() {
            return Err(format!(
                "{file} has no entry for user {name}; add one with: \
                 usermod --add-subuids 100000-165535 --add-subgids 100000-165535 {name}"
            )
            .into());
        }
    }
    Ok(())
}

fn is_installed(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|path| path.join(program).is_file()))
}

/// The ID and name of the current user.
fn user() -> io::Result<(u32, String)> {
    let id = fs::metadata("/proc/self")?.uid();
    let users = fs::read_to_string("/etc/passwd").unwrap_or_default();
    let name = users.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        (fields.nth(1)?.parse() == Ok(id)).then(|| name.to_owned())
    });
    // Other user databases exist, for example LDAP.
    let name = name.or_else(|| std::env::var("USER").ok());
    Ok((id, name.unwrap_or_else(|| id.to_string())))
}

/// Find the ranges of IDs that a user may use for containers: the first ID and the number of IDs.
fn subordinate_ids(contents: &str, user: u32, name: &str) -> Vec<(u32, u32)> {
    let ranges = contents.lines().filter_map(|line| {
        let mut fields = line.trim().split(':');
        let owner = fields.next()?;
        if owner != name && owner.parse() != Ok(user) {
            return None;
        }
        Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
    });
    ranges.filter(|(_, count)| *count > 0).collect()
}

/// The arguments of `newuidmap`: root in the namespace is the user, other IDs follow without gaps.
fn id_map(own: u32, ranges: &[(u32, u32)]) -> Vec<String> {
    let mut numbers = vec![0, own, 1];
    let mut next = 1;
    for (first, count) in ranges {
        numbers.extend([next, *first, *count]);
        next += count;
    }
    numbers.iter().map(u32::to_string).collect()
}

/// When a process started, in clock ticks since boot.
fn start_time(process: i32) -> Option<u64> {
    let contents = fs::read_to_string(format!("/proc/{process}/stat")).ok()?;
    // The name of the program can contain spaces and parentheses.
    let fields = &contents[contents.rfind(')')? + 1..];
    fields.split_whitespace().nth(19)?.parse().ok()
}

fn keep(state: &Path, data: &Path, slirp: &Path) -> io::Result<()> {
    let own_cgroup = fs::read_to_string("/proc/self/cgroup")?;
    let own_cgroup = own_cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .ok_or_else(|| io::Error::other("cgroup v2 is not in use"))?;
    let cgroup = Path::new(CGROUPS).join(own_cgroup);

    // The current control group becomes the root for the holder and its containers.
    let mut holder = Command::new("/proc/self/exe")
        .args(["internal", "hold"])
        .args([state, data])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = holder.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let mut input = holder.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
    let holder_id = holder.id().cast_signed();
    let mut network = None;
    let mut prepare = || -> io::Result<Child> {
        wait_for_byte(&mut output, "the namespaces cannot be created")?;
        let (user, name) = user()?;
        let group = fs::metadata("/proc/self")?.gid();
        for (program, file, own) in [
            ("newuidmap", "/etc/subuid", user),
            ("newgidmap", "/etc/subgid", group),
        ] {
            let ranges = subordinate_ids(&fs::read_to_string(file)?, user, &name);
            let mut command = Command::new(program);
            command
                .arg(holder_id.to_string())
                .args(id_map(own, &ranges));
            succeed(&mut command)?;
        }

        // A control group can have either processes or children with controllers.
        let processes = cgroup.join("init");
        fs::create_dir_all(&processes)?;
        for process in [holder_id.to_string(), "0".to_owned()] {
            fs::write(processes.join("cgroup.procs"), process)?;
        }
        for controller in fs::read_to_string(cgroup.join("cgroup.controllers"))?.split_whitespace()
        {
            fs::write(
                cgroup.join("cgroup.subtree_control"),
                format!("+{controller}"),
            )?;
        }

        // It exits when its input closes, which happens if this process ends for any reason.
        let mut slirp = Command::new(slirp)
            .args(["--configure", "--mtu=65520", "--disable-host-loopback"])
            .args([
                "--cidr",
                NETWORK,
                "--ready-fd=1",
                "--exit-fd=0",
                "--api-socket",
            ])
            .arg(state.join("network.sock"))
            .args([&holder_id.to_string(), "tap0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(fs::File::create(data.join("network.log"))?)
            .spawn()?;
        let mut ready = slirp.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
        network = Some(slirp);
        wait_for_byte(&mut ready, "the network cannot be created")?;

        input.write_all(b"\n")?;
        wait_for_byte(&mut output, "the namespaces cannot be prepared")?;
        let description = Holder {
            process: holder_id,
            start: start_time(holder_id).ok_or(io::ErrorKind::NotFound)?,
            cgroup: processes,
        };
        let description = serde_json::to_vec(&description)?;
        files::write_atomically(&state.join("namespace.json"), &description, 0o600)?;
        network.take().ok_or(io::ErrorKind::BrokenPipe.into())
    };
    let mut network = match prepare() {
        Ok(network) => network,
        Err(error) => {
            // The holder ends when its input closes.
            let _ = holder.kill();
            return Err(error);
        }
    };
    let mut stdout = io::stdout();
    stdout.write_all(b"1")?;
    stdout.flush()?;

    // Waiting would close the input otherwise.
    let _input = network.stdin.take();
    // Without a network, containers are useless.
    let status = network.wait()?;
    let _ = holder.kill();
    Err(io::Error::other(format!("slirp4netns ended: {status}")))
}

fn wait_for_byte(output: &mut impl Read, message: &str) -> io::Result<()> {
    output
        .read_exact(&mut [0])
        .map_err(|_| io::Error::other(message.to_owned()))
}

fn hold(state: &Path, data: &Path) -> io::Result<()> {
    let flags = UnshareFlags::NEWUSER
        | UnshareFlags::NEWNS
        | UnshareFlags::NEWNET
        // Containers join these if a Pod uses the ones of its host.
        | UnshareFlags::NEWUTS
        | UnshareFlags::NEWIPC
        | UnshareFlags::NEWCGROUP;
    // SAFETY: These flags do not affect file descriptors, and this process has a single thread.
    #[allow(unsafe_code)]
    unsafe { unshare_unsafe(flags) }.map_err(|error| {
        let message = "the kernel does not allow this user to create namespaces";
        io::Error::other(format!("{message}: {error}"))
    })?;
    let mut stdout = io::stdout();
    stdout.write_all(b"1")?;
    stdout.flush()?;
    let mut input = BufReader::new(io::stdin());
    if input.read_line(&mut String::new())? == 0 {
        return Ok(());
    }

    prepare_mounts(state, data)?;
    stdout.write_all(b"1")?;
    stdout.flush()?;
    // Wait until the keeper ends.
    input.read_line(&mut String::new())?;
    Ok(())
}

/// Give containerd the directories that it cannot have as a regular user.
fn prepare_mounts(state: &Path, data: &Path) -> io::Result<()> {
    // Changes on the host stay visible, but not the other way around.
    mount_change(
        "/",
        MountPropagationFlags::DOWNSTREAM | MountPropagationFlags::REC,
    )?;
    let temporary = data.join("run");
    fs::create_dir_all(&temporary)?;
    // Only containers and their parents are visible in here. The kernel refuses to mount a file
    // system directly on itself.
    let flags = MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC;
    mount("cgroup2", &temporary, "cgroup2", flags, None).map_err(failure("mount cgroup2"))?;
    mount_bind(&temporary, CGROUPS).map_err(failure("mount the control groups"))?;
    unmount(&temporary, UnmountFlags::DETACH)?;

    // containerd needs to write to the first one, and network plugins to the second one.
    make_writable(Path::new("/run"), &temporary, &["containerd", "netns"])?;
    make_writable(Path::new("/var/lib"), &temporary, &["cni"])?;

    // The resolver of the host can be at a loopback address, which is another one in here.
    let resolver = state.join("resolv.conf");
    fs::write(&resolver, format!("nameserver {RESOLVER}\n"))?;
    match fs::canonicalize("/etc/resolv.conf") {
        Ok(path) => mount_bind(&resolver, &path).map_err(failure("replace resolv.conf"))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

/// Replace a directory of the host by a temporary one with the same directories inside, except for
/// some that belong to root.
fn make_writable(directory: &Path, temporary: &Path, except: &[&str]) -> io::Result<()> {
    let name = directory.display();
    mount_bind_recursive(directory, temporary).map_err(failure(&format!("copy {name}")))?;
    let flags = MountFlags::NOSUID | MountFlags::NODEV;
    mount("tmpfs", directory, "tmpfs", flags, Some(c"mode=755"))
        .map_err(failure(&format!("replace {name}")))?;
    for entry in fs::read_dir(temporary)? {
        let entry = entry?;
        let is_replaced = except.iter().any(|name| entry.file_name() == *name);
        if entry.file_type()?.is_dir() && !is_replaced {
            let target = directory.join(entry.file_name());
            fs::create_dir(&target)?;
            mount_bind_recursive(entry.path(), &target)
                .map_err(failure(&format!("keep {}", target.display())))?;
        }
    }
    Ok(unmount(temporary, UnmountFlags::DETACH)?)
}

fn failure(action: &str) -> impl Fn(rustix::io::Errno) -> io::Error + use<'_> {
    move |error| io::Error::other(format!("cannot {action}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subordinate_ids_are_found_by_name_and_number() {
        let contents = "other:1:2\nme:100000:65536\n1000:300000:10\nme:5:0\nbroken\n";
        let ranges = subordinate_ids(contents, 1000, "me");
        assert_eq!(ranges, [(100_000, 65536), (300_000, 10)]);
        assert!(subordinate_ids(contents, 1001, "you").is_empty());
        let map = id_map(1000, &ranges).join(" ");
        assert_eq!(map, "0 1000 1 1 100000 65536 65537 300000 10");
    }

    #[test]
    fn holders_are_recognized_by_their_start_time() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let namespace = Namespace {
            state: directory.path().to_owned(),
            data: directory.path().to_owned(),
            slirp: PathBuf::new(),
        };
        assert_eq!(namespace.holder(), None);
        let process = std::process::id().cast_signed();
        let mut holder = Holder {
            process,
            start: start_time(process).expect("start time"),
            cgroup: PathBuf::from("/sys/fs/cgroup/init"),
        };
        let write = |holder: &Holder| {
            let contents = serde_json::to_vec(holder).expect("serialize");
            fs::write(directory.path().join("namespace.json"), contents).expect("write");
        };
        write(&holder);
        assert_eq!(namespace.holder(), Some(holder.clone()));
        holder.start += 1;
        write(&holder);
        assert_eq!(namespace.holder(), None);
    }
}
