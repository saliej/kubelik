//! The systemd service of the server.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};

use super::UpgradeError;

const UNIT: &str = "konex.service";

/// The running service that uses a program.
#[derive(Debug)]
pub(super) struct Service {
    is_user: bool,
}

impl Service {
    /// Find the service. `None` if the server does not run as a service with this program.
    pub(super) fn find(program: &Path, database: &Path) -> Result<Option<Self>, UpgradeError> {
        let user = fs::metadata("/proc/self").map_or(0, |process| process.uid());
        let service = Self { is_user: user != 0 };
        let Ok(show) = service.systemctl(&["show", UNIT, "--property=ExecStart,MainPID"]) else {
            // For example without systemd.
            return Ok(None);
        };
        let (process, is_own) = parse(&show, program);
        if process == 0 || !is_own {
            return Ok(None);
        }
        if !uses(process, database) {
            return Err(UpgradeError::Service(format!(
                "the service {UNIT} has another data directory than {}; use the same --config, \
                 --mode, and --data-dir",
                database.parent().unwrap_or(database).display()
            )));
        }
        Ok(Some(service))
    }

    /// Start the new program. Returns before it is ready.
    pub(super) fn restart(&self) -> Result<(), UpgradeError> {
        // Earlier starts must not count.
        let _ = self.systemctl(&["reset-failed", UNIT]);
        self.systemctl(&["restart", "--no-block", UNIT]).map(drop)
    }

    pub(super) fn stop(&self) -> Result<(), UpgradeError> {
        self.systemctl(&["stop", UNIT]).map(drop)
    }

    pub(super) fn start(&self) -> Result<(), UpgradeError> {
        let _ = self.systemctl(&["reset-failed", UNIT]);
        self.systemctl(&["start", "--no-block", UNIT]).map(drop)
    }

    /// Whether systemd does not try to start it any more.
    pub(super) fn has_failed(&self) -> bool {
        self.systemctl(&["show", UNIT, "--property=ActiveState", "--value"])
            .is_ok_and(|state| state.trim() == "failed")
    }

    fn systemctl(&self, arguments: &[&str]) -> Result<String, UpgradeError> {
        let output = Command::new("systemctl")
            .args(self.is_user.then_some("--user"))
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| UpgradeError::Service(format!("systemctl: {error}")))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            let message = String::from_utf8_lossy(&output.stderr);
            Err(UpgradeError::Service(message.trim().to_owned()))
        }
    }
}

/// Read the main process, and whether it was started with a program.
fn parse(show: &str, program: &Path) -> (u32, bool) {
    let mut process = 0;
    let mut is_own = false;
    for line in show.lines() {
        if let Some(value) = line.strip_prefix("MainPID=") {
            process = value.parse().unwrap_or(0);
        } else if let Some(value) = line.strip_prefix("ExecStart=") {
            is_own |= value.contains(&format!("path={} ;", program.display()));
        }
    }
    (process, is_own)
}

/// Whether a process has a file open.
fn uses(process: u32, file: &Path) -> bool {
    let Ok(file) = fs::canonicalize(file) else {
        return false;
    };
    let entries = fs::read_dir(format!("/proc/{process}/fd"));
    let mut entries = entries.into_iter().flatten().flatten();
    entries.any(|entry| fs::read_link(entry.path()).is_ok_and(|target| target == file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_service_is_recognized() {
        let show = "MainPID=12\nExecStart={ path=/usr/local/bin/knx ; argv[]=/usr/local/bin/knx \
                    server ; ignore_errors=no ; start_time=[n/a] ; pid=0 }\n";
        assert_eq!(parse(show, Path::new("/usr/local/bin/knx")), (12, true));
        assert_eq!(parse(show, Path::new("/usr/local/bin/kn")), (12, false));
        assert_eq!(parse("MainPID=0\n", Path::new("/knx")), (0, false));
    }

    #[test]
    fn open_files_are_found() {
        let file = tempfile::NamedTempFile::new().expect("create a file");
        assert!(uses(std::process::id(), file.path()));
        assert!(!uses(std::process::id(), Path::new("/etc/passwd")));
    }
}
