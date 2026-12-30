//! `kbk debug`: collects what somebody else needs to find a problem.
//!
//! The archive contains neither Secrets nor private keys. Values that often are passwords are
//! removed as well.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::{Value, json};
use tar::{Builder, Header};
use time::OffsetDateTime;

use crate::api::document::items;
use crate::config::{EffectiveConfig, Mode};
use crate::datastore::file_time;
use crate::{VERSION, client, doctor};

/// The largest part of each log file.
const MAX_LOG: u64 = 2 * 1024 * 1024;
/// How many messages of the server are included.
const MESSAGES: &str = "5000";
/// How long a program may take. For example, `df` waits forever for some network file systems.
const PROGRAM_TIMEOUT: Duration = Duration::from_secs(20);
const HIDDEN: &str = "[hidden]";
/// Annotations that kubelik and Kubernetes write. Others can contain anything.
const KNOWN_ANNOTATIONS: [&str; 9] = [
    "batch.kubernetes.io/",
    "deployment.kubernetes.io/",
    "deprecated.daemonset.template.generation",
    "kubelik.dev/",
    "kubectl.kubernetes.io/restartedAt",
    "meta.helm.sh/",
    "pv.kubernetes.io/",
    "storageclass.kubernetes.io/",
    "volume.kubernetes.io/",
];
/// Objects that explain most problems. ConfigMaps and Secrets are missing on purpose.
const OBJECTS: [(&str, &str); 18] = [
    ("nodes", "/api/v1/nodes"),
    ("namespaces", "/api/v1/namespaces"),
    ("pods", "/api/v1/pods"),
    ("events", "/api/v1/events"),
    ("services", "/api/v1/services"),
    ("endpointslices", "/apis/discovery.k8s.io/v1/endpointslices"),
    ("persistentvolumes", "/api/v1/persistentvolumes"),
    ("persistentvolumeclaims", "/api/v1/persistentvolumeclaims"),
    ("storageclasses", "/apis/storage.k8s.io/v1/storageclasses"),
    ("deployments", "/apis/apps/v1/deployments"),
    ("replicasets", "/apis/apps/v1/replicasets"),
    ("statefulsets", "/apis/apps/v1/statefulsets"),
    ("daemonsets", "/apis/apps/v1/daemonsets"),
    ("jobs", "/apis/batch/v1/jobs"),
    ("cronjobs", "/apis/batch/v1/cronjobs"),
    ("ingresses", "/apis/networking.k8s.io/v1/ingresses"),
    (
        "networkpolicies",
        "/apis/networking.k8s.io/v1/networkpolicies",
    ),
    ("helmcharts", "/apis/helm.kubelik.dev/v1/helmcharts"),
];
/// Files that describe the machine.
const FILES: [&str; 10] = [
    "/etc/os-release",
    "/proc/version",
    "/proc/meminfo",
    "/proc/loadavg",
    "/proc/filesystems",
    "/proc/self/mountinfo",
    "/proc/net/fib_trie",
    "/proc/net/tcp",
    "/proc/pressure/memory",
    "/sys/fs/cgroup/cgroup.controllers",
];

/// Write an archive to `destination`, which can be a directory. Returns its path.
pub fn collect(
    config: &EffectiveConfig,
    destination: &Path,
    now: OffsetDateTime,
) -> io::Result<PathBuf> {
    let name = format!("kubelik-debug-{}", file_time(now));
    let path = if destination.is_dir() {
        destination.join(format!("{name}.tar.gz"))
    } else {
        destination.to_path_buf()
    };
    let explain = |path: &Path, error: io::Error| {
        io::Error::new(error.kind(), format!("{}: {error}", path.display()))
    };
    if path.try_exists()? {
        return Err(explain(&path, io::ErrorKind::AlreadyExists.into()));
    }
    // An interrupted attempt must not look like a complete archive.
    let mut partial = path.clone().into_os_string();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    let _ = fs::remove_file(&partial);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)
        .map_err(|error| explain(&partial, error))?;
    let mut bundle = Bundle {
        archive: Builder::new(GzEncoder::new(file, Compression::default())),
        name,
        now,
    };
    let result = bundle.fill(config).and_then(|()| {
        let mut file = bundle.archive.into_inner()?.finish()?;
        file.flush()?;
        fs::rename(&partial, &path)
    });
    if result.is_err() {
        let _ = fs::remove_file(&partial);
    }
    result.map(|()| path)
}

struct Bundle {
    archive: Builder<GzEncoder<File>>,
    name: String,
    now: OffsetDateTime,
}

impl Bundle {
    fn fill(&mut self, config: &EffectiveConfig) -> io::Result<()> {
        self.add("version.txt", format!("kbk {VERSION}\n").as_bytes())?;
        self.add_json("config.json", &json!(config))?;
        let checks = doctor::examine(config);
        self.add("doctor.txt", doctor::describe(&checks).as_bytes())?;
        match client::status(config) {
            Ok(status) => {
                self.add_json("status.json", &status)?;
                self.add_server(config)?;
            }
            Err(error) => self.add("status.txt", format!("{error}\n").as_bytes())?,
        }

        for path in FILES {
            if let Ok(contents) = fs::read(path) {
                let name = path.trim_start_matches('/').replace('/', "-");
                self.add(&format!("host/{name}.txt"), &contents)?;
            }
        }
        let user: &[&str] = match config.mode {
            Mode::Rootless => &["--user"],
            Mode::Rootful => &[],
        };
        let unit = ["--unit", "kubelik"];
        let journal = ["--no-pager", "--output", "short-iso", "--lines", MESSAGES];
        let messages = run("journalctl", &[user, &unit, &journal].concat());
        self.add("logs/kubelik.log", &messages)?;
        let show = [user, &["--no-pager", "status", "kubelik"]].concat();
        self.add("logs/systemd.txt", &run("systemctl", &show))?;
        let log = config.data_dir.join("agent/containerd.log");
        if let Ok(contents) = read_end(&log) {
            self.add("logs/containerd.log", &contents)?;
        }
        let directory = config.data_dir.to_string_lossy();
        let disk = run("df", &["--human-readable", "--", &directory]);
        self.add("host/disk.txt", &disk)
    }

    /// Add what only the server knows.
    fn add_server(&mut self, config: &EffectiveConfig) -> io::Result<()> {
        if let Ok(metrics) = client::get_text(config, "/metrics") {
            self.add("metrics.txt", metrics.as_bytes())?;
        }
        for (name, path) in OBJECTS {
            match client::get(config, path) {
                Ok(mut list) => {
                    hide(&mut list);
                    self.add_json(&format!("objects/{name}.json"), &list)?;
                }
                Err(error) => {
                    let message = format!("{error}\n");
                    self.add(&format!("objects/{name}.txt"), message.as_bytes())?;
                }
            }
        }
        // The add-ons explain problems with names and connections.
        let path = "/api/v1/namespaces/kube-system/pods";
        let pods = client::get(config, path).unwrap_or_default();
        for pod in items(&pods["items"]) {
            let name = pod["metadata"]["name"].as_str().unwrap_or_default();
            let path = format!("{path}/{name}/log?tailLines=1000");
            if let Ok(log) = client::get_text(config, &path) {
                self.add(&format!("logs/{name}.log"), log.as_bytes())?;
            }
        }
        Ok(())
    }

    fn add_json(&mut self, name: &str, value: &Value) -> io::Result<()> {
        self.add(name, format!("{value:#}\n").as_bytes())
    }

    fn add(&mut self, name: &str, contents: &[u8]) -> io::Result<()> {
        let mut header = Header::new_gnu();
        header.set_mode(0o600);
        header.set_mtime(self.now.unix_timestamp().try_into().unwrap_or(0));
        header.set_size(contents.len() as u64);
        let path = format!("{}/{name}", self.name);
        self.archive.append_data(&mut header, path, contents)
    }
}

/// Run a program. Its failure is part of the result, because it can explain something as well.
fn run(program: &str, arguments: &[&str]) -> Vec<u8> {
    let mut command = Command::new(program);
    command.args(arguments).stdin(Stdio::null());
    let (sender, receiver) = mpsc::channel();
    // It cannot be stopped while it waits for the kernel, so the thread stays behind.
    thread::spawn(move || sender.send(command.output()));
    match receiver.recv_timeout(PROGRAM_TIMEOUT) {
        Ok(Ok(output)) => [output.stdout, output.stderr].concat(),
        Ok(Err(error)) => format!("{program}: {error}\n").into_bytes(),
        Err(_) => format!("{program}: does not end\n").into_bytes(),
    }
}

fn read_end(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(MAX_LOG)))?;
    let mut contents = Vec::new();
    file.take(MAX_LOG).read_to_end(&mut contents)?;
    Ok(contents)
}

/// Remove values that can be passwords: variables of containers, headers of requests, values of
/// charts, attributes of volumes, parts of URLs, and annotations, which can contain whole objects.
fn hide(value: &mut Value) {
    match value {
        Value::Array(entries) => entries.iter_mut().for_each(hide),
        Value::Object(fields) => {
            for (key, value) in fields.iter_mut() {
                let is_map = value.is_object();
                if is_map && ["options", "values", "volumeAttributes"].contains(&key.as_str()) {
                    *value = HIDDEN.into();
                } else if key == "annotations" {
                    for (name, value) in value.as_object_mut().into_iter().flatten() {
                        if !KNOWN_ANNOTATIONS
                            .iter()
                            .any(|known| name.starts_with(known))
                        {
                            *value = HIDDEN.into();
                        }
                    }
                } else if ["env", "httpHeaders"].contains(&key.as_str()) {
                    for entry in value.as_array_mut().into_iter().flatten() {
                        if let Some(value) = entry.get_mut("value") {
                            *value = HIDDEN.into();
                        }
                    }
                } else if key == "command" || key == "args" {
                    // The name of the program is useful, but passwords can come after it.
                    let is_command = key == "command";
                    let words = value.as_array_mut().into_iter().flatten();
                    for word in words.skip(usize::from(is_command)) {
                        *word = HIDDEN.into();
                    }
                } else if key == "managedFields" {
                    // Large, and rarely useful.
                    *value = json!([]);
                } else {
                    hide(value);
                }
            }
        }
        Value::String(text) => {
            if let Some(url) = without_credentials(text) {
                *text = url;
            }
        }
        _ => {}
    }
}

/// The user and the query of a URL can be credentials. Returns `None` if there are none.
fn without_credentials(text: &str) -> Option<String> {
    let (scheme, rest) = text.split_once("://")?;
    if text.contains(char::is_whitespace) {
        return None;
    }
    let (rest, query) = match rest.split_once('?') {
        Some((rest, _)) => (rest, format!("?{HIDDEN}")),
        None => (rest, String::new()),
    };
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (user, host) = match host.rsplit_once('@') {
        Some((_, host)) => (format!("{HIDDEN}@"), host),
        None => (String::new(), host),
    };
    let is_hidden = !user.is_empty() || !query.is_empty();
    is_hidden.then(|| format!("{scheme}://{user}{host}{path}{query}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn possible_passwords_are_hidden() {
        let mut list = json!({"items": [{
            "metadata": {
                "name": "db",
                "annotations": {
                    "kubectl.kubernetes.io/last-applied-configuration": "secret1",
                    "example.com/copy": "secret4",
                    "deployment.kubernetes.io/revision": "revision7",
                },
            },
            "spec": {
                "values": {"password": "secret2"},
                "repository": "https://me:secret5@charts.example.com/a?token=secret6",
                "csi": {"volumeAttributes": {"key": "secret7"}},
                "template": {"spec": {"containers": [{
                    "image": "db:1",
                    "env": [{"name": "PASSWORD", "value": "secret3"}, {"name": "IP", "valueFrom": {}}],
                    "command": ["mysqld", "--password", "secret9"],
                    "args": ["secret10"],
                    "readinessProbe": {"exec": {"command": ["mysql", "-psecret11"]}},
                    "livenessProbe": {"httpGet": {
                        "httpHeaders": [{"name": "Authorization", "value": "secret8"}],
                    }},
                }]}},
                "affinity": {"values": ["a"]},
            },
        }]});
        hide(&mut list);
        let text = list.to_string();
        assert!(!text.contains("secret"), "{text}");
        for kept in [
            "db:1",
            "mysqld",
            "PASSWORD",
            "valueFrom",
            "[\"a\"]",
            "revision7",
            "Authorization",
            "charts.example.com/a?",
        ] {
            assert!(text.contains(kept), "{kept}: {text}");
        }
    }
}
