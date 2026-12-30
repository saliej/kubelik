//! `kbk doctor`: looks for problems of the machine and the server, and says how to solve them.

use std::fs;
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use rustix::fs::statvfs;
use serde::Serialize;
use serde_json::Value;
use time::OffsetDateTime;

use crate::agent;
use crate::api::document::{items, parse_timestamp, text};
use crate::client;
use crate::config::{EffectiveConfig, Mode};
use crate::datastore::Snapshots;
use crate::pki;

/// The oldest kernels that work. Older ones cannot mount an overlay without root.
const MIN_KERNEL: (u32, u32) = (5, 10);
const MIN_KERNEL_ROOTLESS: (u32, u32) = (5, 11);
/// Each container needs a few. The default of the kernel is 128.
const MIN_INOTIFY: u64 = 256;
/// The number of events that are shown.
const MAX_EVENTS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Ok,
    /// Works, but something could be better.
    Warning,
    Failed,
}

/// The result of one check.
#[derive(Debug, Clone, Serialize)]
pub struct Check {
    name: &'static str,
    outcome: Outcome,
    message: String,
}

fn check(name: &'static str, result: Result<String, (Outcome, String)>) -> Check {
    let (outcome, message) = match result {
        Ok(message) => (Outcome::Ok, message),
        Err(problem) => problem,
    };
    Check {
        name,
        outcome,
        message,
    }
}

type Finding = Result<String, (Outcome, String)>;

fn warning(message: impl Into<String>) -> Finding {
    Err((Outcome::Warning, message.into()))
}

fn failed(message: impl Into<String>) -> Finding {
    Err((Outcome::Failed, message.into()))
}

/// Check everything.
pub fn examine(config: &EffectiveConfig) -> Vec<Check> {
    let now = OffsetDateTime::now_utc();
    let is_rootless = config.mode == Mode::Rootless;
    let mut checks = vec![
        check("user", check_user(is_rootless)),
        check(
            "kernel",
            check_kernel(&read("/proc/sys/kernel/osrelease"), is_rootless),
        ),
        check("control groups", check_cgroups(is_rootless)),
        check(
            "file watches",
            check_watches(&read("/proc/sys/fs/inotify/max_user_instances")),
        ),
        check("disk space", check_disk(&config.data_dir)),
    ];
    if is_rootless {
        checks.push(check("rootless mode", check_rootless()));
        checks.push(check("start without login", check_lingering()));
    }
    checks.push(check(
        "file permissions",
        check_permissions(&config.data_dir),
    ));
    checks.push(check(
        "certificates",
        check_certificates(&config.data_dir, now),
    ));
    checks.push(check("snapshots", check_snapshots(&config.data_dir, now)));

    let status = client::status(config);
    let (is_running, is_stopped, finding) = match &status {
        Ok(status) => (true, false, describe_status(status)),
        Err(error @ (client::ClientError::NoServer(_) | client::ClientError::NotRunning(_))) => {
            (false, true, warning(error.to_string()))
        }
        Err(error) => (false, false, failed(error.to_string())),
    };
    checks.push(check("server", finding));
    if is_running {
        let events = client::get(config, "/api/v1/events?fieldSelector=type%3DWarning");
        checks.push(check(
            "recent problems",
            match events {
                Ok(events) => describe_events(items(&events["items"])),
                Err(error) => warning(error.to_string()),
            },
        ));
    } else if is_stopped {
        checks.push(check("ports", check_ports(config)));
    }
    checks
}

/// Whether something does not work at all.
pub fn has_failed(checks: &[Check]) -> bool {
    checks.iter().any(|check| check.outcome == Outcome::Failed)
}

/// Describe the results for people.
pub fn describe(checks: &[Check]) -> String {
    let mut lines = String::new();
    for check in checks {
        let state = match check.outcome {
            Outcome::Ok => "ok",
            Outcome::Warning => "warning",
            Outcome::Failed => "FAILED",
        };
        let message = check
            .message
            .replace('\n', "\n                              ");
        let line = format!("{state:<9}{:<21}{message}", check.name);
        lines.push_str(line.trim_end());
        lines.push('\n');
    }
    lines
}

fn read(path: &str) -> String {
    fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn check_user(is_rootless: bool) -> Finding {
    let user = fs::metadata("/proc/self").map_or(0, |process| process.uid());
    match (is_rootless, user) {
        (false, 0) => Ok("root".to_owned()),
        (false, _) => failed("rootful mode needs root; run this command with sudo"),
        (true, 0) => warning("rootless mode is meant for a regular user; use --mode rootful"),
        (true, user) => Ok(format!("regular user {user}")),
    }
}

fn check_kernel(release: &str, is_rootless: bool) -> Finding {
    let mut numbers = release.split(['.', '-']).map(str::parse::<u32>);
    let (Some(Ok(major)), Some(Ok(minor))) = (numbers.next(), numbers.next()) else {
        return warning(format!("cannot understand the version {release:?}"));
    };
    let oldest = if is_rootless {
        MIN_KERNEL_ROOTLESS
    } else {
        MIN_KERNEL
    };
    if (major, minor) < oldest {
        let (major, minor) = oldest;
        return failed(format!("Linux {release} is older than {major}.{minor}"));
    }
    if !read("/proc/filesystems").contains("overlay") && !Path::new("/sys/module/overlay").exists()
    {
        return warning(format!(
            "Linux {release}; the overlay file system is not loaded, which modprobe overlay does"
        ));
    }
    Ok(format!("Linux {release}"))
}

fn check_cgroups(is_rootless: bool) -> Finding {
    let root = "/sys/fs/cgroup/cgroup.controllers";
    if !Path::new(root).exists() {
        return failed(
            "version 2 is required; start the machine with systemd.unified_cgroup_hierarchy=1",
        );
    }
    let all = read(root);
    let missing = missing_controllers(&all);
    if !missing.is_empty() {
        let enable: Vec<_> = missing
            .iter()
            .map(|name| format!("cgroup_enable={name}"))
            .collect();
        return warning(format!(
            "limits for {} do not work, because the kernel has turned the controllers off; add {} \
             to its command line",
            missing.join(" and "),
            enable.join(" ")
        ));
    }
    if !is_rootless {
        return Ok(format!("version 2 with {all}"));
    }
    let user = fs::metadata("/proc/self").map_or(0, |process| process.uid());
    let delegated = read(&format!(
        "/sys/fs/cgroup/user.slice/user-{user}.slice/user@{user}.service/cgroup.controllers"
    ));
    let missing = missing_controllers(&delegated);
    if missing.is_empty() {
        return Ok(format!("version 2 with {delegated}"));
    }
    warning(format!(
        "limits for {} do not work, because the user session has no such controllers; an \
         administrator can add Delegate=cpu cpuset io memory pids to user@.service",
        missing.join(" and ")
    ))
}

fn missing_controllers(present: &str) -> Vec<&'static str> {
    let is_missing = |name: &&str| !present.split(' ').any(|present| present == *name);
    let needed = ["cpu", "memory", "pids"].into_iter();
    needed.filter(is_missing).collect()
}

fn check_watches(limit: &str) -> Finding {
    match limit.parse::<u64>() {
        Ok(limit) if limit < MIN_INOTIFY => warning(format!(
            "only {limit} are possible for each user, and programs in Pods can fail with \"too many \
             open files\"; raise the limit with sysctl fs.inotify.max_user_instances=1024"
        )),
        Ok(limit) => Ok(format!("{limit} for each user")),
        Err(_) => Ok("no limit".to_owned()),
    }
}

/// The closest directory that exists.
fn existing(path: &Path) -> &Path {
    path.ancestors()
        .find(|path| path.exists())
        .unwrap_or(Path::new("/"))
}

fn check_disk(data_dir: &Path) -> Finding {
    let directory = existing(data_dir);
    let stat = match statvfs(directory) {
        Ok(stat) => stat,
        Err(error) => return warning(format!("{}: {error}", directory.display())),
    };
    let (total, free) = (stat.f_blocks * stat.f_frsize, stat.f_bavail * stat.f_frsize);
    let shown = format!(
        "{} MiB of {} MiB are free for {}",
        free >> 20,
        total >> 20,
        data_dir.display()
    );
    let (evict, collect) = agent::disk_limits(total);
    if free < evict {
        failed(format!("{shown}; Pods that use much space have to end"))
    } else if free < collect {
        warning(format!("{shown}; unused images are removed"))
    } else {
        Ok(shown)
    }
}

fn check_rootless() -> Finding {
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        return failed("XDG_RUNTIME_DIR is not set, which needs a login session with systemd");
    }
    for (file, blocked) in [
        ("/proc/sys/user/max_user_namespaces", "0"),
        ("/proc/sys/kernel/unprivileged_userns_clone", "0"),
    ] {
        if read(file) == blocked {
            return failed(format!("user namespaces are turned off by {file}"));
        }
    }
    if let Err(error) = agent::namespace::check_requirements() {
        return failed(error.to_string());
    }
    let restriction = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns";
    // Programs with a profile show its name here.
    if read(restriction) == "1" && read("/proc/self/attr/current") == "unconfined" {
        return warning(
            "AppArmor blocks user namespaces for programs without a profile, so that Pods do not \
             start; docs/installation.md contains a profile for kbk",
        );
    }
    Ok("user namespaces are available".to_owned())
}

fn check_lingering() -> Finding {
    let user = fs::metadata("/proc/self").map_or(0, |process| process.uid());
    let users = fs::read_to_string("/etc/passwd").unwrap_or_default();
    let name = users.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        (fields.nth(1)? == user.to_string()).then(|| name.to_owned())
    });
    let name = name.or_else(|| std::env::var("USER").ok());
    let name = name.unwrap_or_else(|| user.to_string());
    if Path::new("/var/lib/systemd/linger").join(&name).exists() {
        Ok("the server can run while nobody is logged in".to_owned())
    } else {
        warning(format!(
            "Pods end when the last session of {name} ends; loginctl enable-linger keeps them"
        ))
    }
}

fn check_permissions(data_dir: &Path) -> Finding {
    if fs::metadata(data_dir).is_ok_and(|metadata| metadata.permissions().mode() & 0o077 != 0) {
        let path = data_dir.display();
        return failed(format!("others can access {path}; run: chmod 700 {path}"));
    }
    let entries = pki::files(&data_dir.join("pki")).unwrap_or_default();
    let private = entries
        .into_iter()
        .filter(|path| path.extension().is_some_and(|extension| extension == "key"))
        .chain(["admin.kubeconfig", "kubelik.db"].map(|name| data_dir.join(name)));
    let mut count = 0;
    for path in private {
        match fs::metadata(&path) {
            Ok(metadata) if metadata.permissions().mode() & 0o077 != 0 => {
                let path = path.display();
                return failed(format!("others can access {path}; run: chmod 600 {path}"));
            }
            Ok(_) => count += 1,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return failed(format!("{}: {error}", path.display())),
        }
    }
    Ok(format!("{count} private files"))
}

fn check_certificates(data_dir: &Path, now: OffsetDateTime) -> Finding {
    let expiry = match pki::expiry(&data_dir.join("pki")) {
        Ok(Some(expiry)) => expiry,
        Ok(None) => return Ok("there are none yet".to_owned()),
        Err(error) => return failed(error.to_string()),
    };
    let left = (expiry.authority - now).whole_days();
    if left < 60 {
        return failed(format!(
            "the certificate authority expires on {}; stop the server and run kbk cert rotate --all",
            expiry.authority.date()
        ));
    }
    if expiry.issued <= now {
        return warning(format!(
            "they expired on {}; the server renews them when it runs",
            expiry.issued.date()
        ));
    }
    Ok(format!("valid until {}", expiry.issued.date()))
}

fn check_snapshots(data_dir: &Path, now: OffsetDateTime) -> Finding {
    match Snapshots::new(data_dir.join("snapshots")).list() {
        Ok(list) => match list.first() {
            Some(last) => {
                let age = (now - last.time).whole_seconds().max(0);
                let age = crate::api::short_duration(age);
                Ok(format!("{}, the latest is {age} old", list.len()))
            }
            None => Ok("there are none yet".to_owned()),
        },
        Err(error) => warning(error.to_string()),
    }
}

fn check_ports(config: &EffectiveConfig) -> Finding {
    let mut ports = vec![config.api.port];
    if config.addons.ingress {
        ports.extend(match config.mode {
            Mode::Rootful => [80, 443],
            Mode::Rootless => [10080, 10443],
        });
    }
    for port in &ports {
        let address = if *port == config.api.port {
            SocketAddr::new(config.api.bind_address, *port)
        } else {
            SocketAddr::from(([0, 0, 0, 0], *port))
        };
        if let Err(error) = TcpListener::bind(address) {
            return failed(match error.kind() {
                ErrorKind::AddrInUse => {
                    format!("another program uses {address}; ss -ltnp shows which one")
                }
                ErrorKind::AddrNotAvailable => {
                    format!("this machine does not have the address {}", address.ip())
                }
                ErrorKind::PermissionDenied => {
                    format!("only root can use the port {port}; choose another one")
                }
                _ => format!("{address}: {error}"),
            });
        }
    }
    let ports: Vec<_> = ports.iter().map(u16::to_string).collect();
    Ok(format!("{} can be used", ports.join(", ")))
}

fn describe_status(status: &Value) -> Finding {
    let mut problems = Vec::new();
    let mut is_failed = false;
    for part in items(&status["components"])
        .iter()
        .chain(items(&status["addons"]))
    {
        let state = text(part, &["state"]);
        if ["ok", "disabled"].contains(&state) {
            continue;
        }
        is_failed |= state == "failed";
        let line = format!(
            "{} {state}: {}",
            text(part, &["name"]),
            text(part, &["message"])
        );
        problems.push(line.trim_end_matches([':', ' ']).to_owned());
    }
    let message = problems.join("\n");
    match (problems.is_empty(), is_failed) {
        (true, _) => Ok("all parts work".to_owned()),
        (_, true) => failed(message),
        _ => warning(message),
    }
}

/// Show the latest warnings about objects.
fn describe_events(events: &[Value]) -> Finding {
    let time = |event: &Value| {
        ["lastTimestamp", "eventTime"]
            .iter()
            .find_map(|key| parse_timestamp(text(event, &[key])))
    };
    let mut events: Vec<_> = events.iter().collect();
    events.sort_by_key(|event| std::cmp::Reverse(time(event)));
    if events.is_empty() {
        return Ok("no warnings in the last hour".to_owned());
    }
    let lines: Vec<_> = events
        .iter()
        .take(MAX_EVENTS)
        .map(|event| {
            let object = &event["involvedObject"];
            let namespace = text(object, &["namespace"]);
            let separator = if namespace.is_empty() { "" } else { "/" };
            let message = text(event, &["message"]).trim();
            let message: String = message.chars().take(200).collect();
            format!(
                "{} {namespace}{separator}{}: {}: {}",
                text(object, &["kind"]),
                text(object, &["name"]),
                text(event, &["reason"]),
                message.replace('\n', " ")
            )
        })
        .collect();
    let more = events.len().saturating_sub(MAX_EVENTS);
    let more = if more == 0 {
        String::new()
    } else {
        format!("\nand {more} more; kubectl get events --all-namespaces shows them")
    };
    warning(lines.join("\n") + &more)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn old_kernels_are_recognized() {
        for (release, rootless, is_ok) in [
            ("6.12.1-arch1", true, true),
            ("5.10.0", false, true),
            ("5.10.0", true, false),
            ("5.4.0-150-generic", false, false),
            ("4.19", false, false),
        ] {
            let failed = matches!(check_kernel(release, rootless), Err((Outcome::Failed, _)));
            assert_eq!(!failed, is_ok, "{release}");
        }
        assert!(check_watches("128").is_err());
        assert!(check_watches("1024").is_ok());
    }

    #[test]
    fn missing_controllers_are_found() {
        assert_eq!(missing_controllers("cpuset cpu io pids"), ["memory"]);
        assert!(missing_controllers("cpu memory pids").is_empty());
        assert_eq!(missing_controllers("").len(), 3);
    }

    #[test]
    fn problems_of_the_server_are_shown() {
        let part = |name: &str, state: &str, message: &str| json!({"name": name, "state": state, "message": message});
        let status = json!({
            "components": [part("node", "ok", "x"), part("network", "failed", "no rules")],
            "addons": [part("dns", "starting", ""), part("storage", "disabled", "")],
        });
        let result = describe_status(&status);
        let expected = "network failed: no rules\ndns starting";
        assert_eq!(result, Err((Outcome::Failed, expected.to_owned())));
        let checks = [
            check("server", result),
            check("kernel", Ok("Linux".to_owned())),
        ];
        assert!(has_failed(&checks));
        assert_eq!(
            describe(&checks),
            "FAILED   server               network failed: no rules\n                              \
             dns starting\nok       kernel               Linux\n"
        );
    }

    #[test]
    fn the_latest_warnings_come_first() {
        let event = |name: &str, minute: u32| {
            json!({
                "involvedObject": {"kind": "Pod", "namespace": "a", "name": name},
                "reason": "BackOff",
                "message": "it\nfails",
                "lastTimestamp": format!("2026-01-01T00:{minute:02}:00Z"),
            })
        };
        let events: Vec<_> = (0..12)
            .map(|index| event(&index.to_string(), index))
            .collect();
        let Err((Outcome::Warning, message)) = describe_events(&events) else {
            panic!("no warning");
        };
        assert!(
            message.starts_with("Pod a/11: BackOff: it fails\nPod a/10:"),
            "{message}"
        );
        assert!(message.contains("and 2 more"), "{message}");
    }
}
