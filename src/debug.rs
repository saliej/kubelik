//! `knx debug`: collects what somebody else needs to find a problem.
//!
//! The archive contains neither Secrets nor private keys. Values that often are passwords are
//! removed as well.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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
const HIDDEN: &str = "[hidden]";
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
    ("helmcharts", "/apis/helm.konex.dev/v1/helmcharts"),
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
    let name = format!("konex-debug-{}", file_time(now));
    let path = if destination.is_dir() {
        destination.join(format!("{name}.tar.gz"))
    } else {
        destination.to_path_buf()
    };
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", path.display())))?;
    let mut bundle = Bundle {
        archive: Builder::new(GzEncoder::new(file, Compression::default())),
        name,
        now,
    };
    let result = bundle.fill(config).and_then(|()| {
        let mut file = bundle.archive.into_inner()?.finish()?;
        file.flush()
    });
    if result.is_err() {
        let _ = fs::remove_file(&path);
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
        self.add("version.txt", format!("knx {VERSION}\n").as_bytes())?;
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
        let unit = ["--unit", "konex"];
        let journal = ["--no-pager", "--output", "short-iso", "--lines", MESSAGES];
        let messages = run("journalctl", &[user, &unit, &journal].concat());
        self.add("logs/konex.log", &messages)?;
        let show = [user, &["--no-pager", "status", "konex"]].concat();
        self.add("logs/systemd.txt", &run("systemctl", &show))?;
        let log = config.data_dir.join("agent/containerd.log");
        if let Ok(contents) = read_end(&log) {
            self.add("logs/containerd.log", &contents)?;
        }
        self.add("host/disk.txt", &run("df", &["--human-readable"]))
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
    let output = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(output) => [output.stdout, output.stderr].concat(),
        Err(error) => format!("{program}: {error}\n").into_bytes(),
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

/// Remove values that can be passwords: variables of containers, values of charts, and copies of
/// whole objects in annotations.
fn hide(value: &mut Value) {
    match value {
        Value::Array(entries) => entries.iter_mut().for_each(hide),
        Value::Object(fields) => {
            for (key, value) in fields.iter_mut() {
                let is_copy = key == "kubectl.kubernetes.io/last-applied-configuration";
                let is_chart = key == "values" && value.is_object();
                if is_copy || is_chart {
                    *value = HIDDEN.into();
                } else if key == "env" {
                    for variable in value.as_array_mut().into_iter().flatten() {
                        if let Some(value) = variable.get_mut("value") {
                            *value = HIDDEN.into();
                        }
                    }
                } else if key == "managedFields" {
                    // Large, and rarely useful.
                    *value = json!([]);
                } else {
                    hide(value);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn possible_passwords_are_hidden() {
        let mut list = json!({"items": [{
            "metadata": {
                "name": "db",
                "annotations": {"kubectl.kubernetes.io/last-applied-configuration": "secret1"},
            },
            "spec": {
                "values": {"password": "secret2"},
                "template": {"spec": {"containers": [{
                    "image": "db:1",
                    "env": [{"name": "PASSWORD", "value": "secret3"}, {"name": "IP", "valueFrom": {}}],
                }]}},
                "affinity": {"values": ["a"]},
            },
        }]});
        hide(&mut list);
        let text = list.to_string();
        assert!(!text.contains("secret"), "{text}");
        for kept in ["db:1", "PASSWORD", "valueFrom", "[\"a\"]"] {
            assert!(text.contains(kept), "{kept}: {text}");
        }
    }
}
