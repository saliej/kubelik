//! The systemd service of the server.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};

use super::UpgradeError;

const UNIT: &str = "kubelik.service";

/// States in which systemd runs the service or is about to start it again.
const RUNNING: [&str; 4] = ["active", "activating", "deactivating", "reloading"];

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
        let properties = "--property=ExecStart,MainPID,ActiveState";
        let Ok(show) = service.systemctl(&["show", UNIT, properties]) else {
            // For example without systemd.
            return Ok(None);
        };
        let show = parse(&show);
        if !RUNNING.contains(&show.state)
            || !show.programs.iter().any(|path| is_same(path, program))
        {
            return Ok(None);
        }
        // Between two starts, there is no process that could show it.
        if show.state == "active" && show.process != 0 && !uses(show.process, database) {
            return Err(UpgradeError::Service(format!(
                "the service {UNIT} has another data directory than {}; use the same --config, \
                 --mode, and --data-dir",
                database.parent().unwrap_or(database).display()
            )));
        }
        Ok(Some(service))
    }

    /// Whether the service runs the previous version of a program before each start.
    pub(super) fn has_guard(&self, program: &Path) -> bool {
        let previous = super::previous(program);
        self.systemctl(&["show", UNIT, "--property=ExecStartPre"])
            .is_ok_and(|show| {
                let mut words = show.split(|character: char| {
                    character.is_whitespace() || ['"', '\'', ';'].contains(&character)
                });
                words.any(|word| is_same(Path::new(word), &previous))
            })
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

/// What systemd says about the service.
#[derive(Debug, Default, PartialEq, Eq)]
struct Show<'a> {
    state: &'a str,
    process: u32,
    programs: Vec<&'a Path>,
}

fn parse(show: &str) -> Show<'_> {
    let mut result = Show::default();
    for line in show.lines() {
        match line.split_once('=') {
            Some(("ActiveState", value)) => result.state = value,
            Some(("MainPID", value)) => result.process = value.parse().unwrap_or(0),
            Some(("ExecStart", value)) => {
                let path = value.split_once("path=").map(|(_, rest)| rest);
                let path = path.and_then(|rest| Some(rest.split_once(" ;")?.0));
                result.programs.extend(path.map(Path::new));
            }
            _ => {}
        }
    }
    result
}

/// Whether two paths are the same file name in the same directory. The file does not have to exist.
fn is_same(path: &Path, other: &Path) -> bool {
    if path == other || fs::canonicalize(path).is_ok_and(|path| path == other) {
        return true;
    }
    let directory = |path: &Path| fs::canonicalize(path.parent()?).ok();
    path.is_absolute()
        && path.file_name() == other.file_name()
        && directory(path).is_some_and(|found| Some(found) == directory(other))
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
        let show = "MainPID=12\nActiveState=active\nExecStart={ path=/usr/local/bin/kbk ; argv[]=/usr/local/bin/kbk \
                    server ; ignore_errors=no ; start_time=[n/a] ; pid=0 }\n";
        let expected = Show {
            state: "active",
            process: 12,
            programs: vec![Path::new("/usr/local/bin/kbk")],
        };
        assert_eq!(parse(show), expected);
        assert_eq!(parse("MainPID=0\n"), Show::default());
    }

    #[test]
    fn links_lead_to_the_same_program() {
        let directory = tempfile::tempdir().expect("create temp directory");
        let directory = fs::canonicalize(directory.path()).expect("canonicalize");
        let (real, link) = (directory.join("real"), directory.join("link"));
        fs::create_dir(&real).expect("create");
        fs::write(real.join("kbk"), "").expect("write");
        std::os::unix::fs::symlink(&real, &link).expect("link");
        std::os::unix::fs::symlink(real.join("kbk"), directory.join("k")).expect("link");
        assert!(is_same(&link.join("kbk"), &real.join("kbk")));
        assert!(is_same(&directory.join("k"), &real.join("kbk")));
        assert!(is_same(
            &link.join("kbk.previous"),
            &real.join("kbk.previous")
        ));
        assert!(!is_same(
            &directory.join("k.previous"),
            &real.join("kbk.previous")
        ));
        assert!(!is_same(Path::new("kbk"), &real.join("kbk")));
    }

    #[test]
    fn open_files_are_found() {
        let file = tempfile::NamedTempFile::new().expect("create a file");
        assert!(uses(std::process::id(), file.path()));
        assert!(!uses(std::process::id(), Path::new("/etc/passwd")));
    }
}
