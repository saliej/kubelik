//! What systemd does on other machines: `kbk server` as the first process of a container (ADR 0052).

use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode};

use rustix::mount::{MountFlags, MountPropagationFlags, mount, mount_change};
use rustix::process::{Pid, Signal, WaitOptions, kill_process, wait};
use tokio::signal::unix::{SignalKind, signal};

/// Tells the server that nothing continues without it.
const VARIABLE: &str = "KUBELIK_CONTAINER";
const CGROUPS: &str = "/sys/fs/cgroup";

/// Whether this process has to act for a whole container.
pub(crate) fn is_first() -> bool {
    std::process::id() == 1
}

/// Whether the server runs in a container that ends with it.
pub(crate) fn is_inside() -> bool {
    std::env::var_os(VARIABLE).is_some()
}

/// Prepare the container, and run this program again as another process until it ends.
pub(crate) fn run() -> io::Result<ExitCode> {
    prepare().map_err(|error| {
        if error.kind() == ErrorKind::PermissionDenied {
            return io::Error::other(format!(
                "the container needs the option --privileged: {error}"
            ));
        }
        error
    })?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(supervise())
}

fn prepare() -> io::Result<()> {
    // Nothing from the last start of the container is valid.
    for (path, mode) in [("/run", c"mode=755"), ("/tmp", c"mode=1777")] {
        fs::create_dir_all(path)?;
        if fs::metadata(path)?.dev() == fs::metadata("/")?.dev() {
            let options = MountFlags::NOSUID | MountFlags::NODEV;
            mount("tmpfs", path, "tmpfs", options, mode)?;
        }
    }
    // Volumes of Pods can share what they mount.
    let shared = MountPropagationFlags::SHARED | MountPropagationFlags::REC;
    mount_change("/", shared)?;
    let root = Path::new(CGROUPS);
    // Only a group that is not the real root has a type.
    if root.join("cgroup.type").exists() {
        // A group can have either processes or children with controllers.
        let own = root.join("init");
        fs::create_dir_all(&own)?;
        for process in fs::read_to_string(root.join("cgroup.procs"))?.lines() {
            match fs::write(own.join("cgroup.procs"), process) {
                // It has ended.
                Err(error) if error.raw_os_error() == Some(3) => {}
                result => result?,
            }
        }
    }
    Ok(())
}

async fn supervise() -> io::Result<ExitCode> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut ended = signal(SignalKind::child())?;
    let server = Command::new("/proc/self/exe")
        .args(std::env::args_os().skip(1))
        .env(VARIABLE, "1")
        // Otherwise, a terminal sends its signals to both.
        .process_group(0)
        .spawn()?;
    let server = Pid::from_child(&server);
    loop {
        let forwarded = tokio::select! {
            _ = terminate.recv() => Some(Signal::TERM),
            _ = interrupt.recv() => Some(Signal::INT),
            _ = ended.recv() => None,
        };
        if let Some(signal) = forwarded {
            kill_process(server, signal)?;
        }
        // Everything whose parent has ended belongs to this process.
        while let Ok(Some((process, status))) = wait(WaitOptions::NOHANG) {
            if process == server {
                let code = status
                    .exit_status()
                    .and_then(|code| u8::try_from(code).ok());
                return Ok(code.map_or(ExitCode::FAILURE, ExitCode::from));
            }
        }
    }
}
