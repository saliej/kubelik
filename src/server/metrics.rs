//! Numbers about the server and its containers in the text format of Prometheus.

use std::collections::HashMap;
use std::fmt::Write;
use std::fs;

use axum::extract::State as Shared;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use rustix::param::page_size;
use serde_json::Value;
use time::OffsetDateTime;

use super::http::{AppState, blocking};
use super::status::components;
use crate::addons::State;
use crate::api::document::{name, text};
use crate::api::{ApiError, Filter, PODS, Resource, Scope};
use crate::telemetry::{BUCKETS, Durations, RequestKind};
use crate::usage::Reading;
use crate::{KUBERNETES_VERSION, VERSION};

const CONTENT: &str = "text/plain; version=0.0.4; charset=utf-8";

pub(super) async fn respond(Shared(state): Shared<AppState>) -> Result<Response, ApiError> {
    let text = blocking(move || render(&state)).await?;
    Ok(([(CONTENT_TYPE, CONTENT)], text).into_response())
}

/// Collects lines of the output.
#[derive(Default)]
struct Output(String);

impl Output {
    /// Start a metric. The lines with its values must follow immediately.
    fn describe(&mut self, name: &str, kind: &str, help: &str) {
        let _ = writeln!(self.0, "# HELP {name} {help}\n# TYPE {name} {kind}");
    }

    fn value(&mut self, name: &str, labels: &[(&str, &str)], value: f64) {
        self.0.push_str(name);
        for (index, (label, value)) in labels.iter().enumerate() {
            self.0.push(if index == 0 { '{' } else { ',' });
            let value = value
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n");
            let _ = write!(self.0, "{label}=\"{value}\"");
        }
        if !labels.is_empty() {
            self.0.push('}');
        }
        let _ = writeln!(self.0, " {value}");
    }

    fn single(&mut self, name: &str, kind: &str, help: &str, value: f64) {
        self.describe(name, kind, help);
        self.value(name, &[], value);
    }

    #[allow(clippy::cast_precision_loss)]
    fn durations(&mut self, name: &str, labels: &[(&str, &str)], durations: &Durations) {
        let mut total = 0;
        let bucket = format!("{name}_bucket");
        let mut all = labels.to_vec();
        for (limit, count) in BUCKETS.iter().zip(durations.buckets) {
            total += count;
            let limit = limit.to_string();
            let mut labels = labels.to_vec();
            labels.push(("le", &limit));
            self.value(&bucket, &labels, total as f64);
        }
        all.push(("le", "+Inf"));
        self.value(&bucket, &all, durations.count as f64);
        self.value(&format!("{name}_sum"), labels, durations.sum);
        self.value(&format!("{name}_count"), labels, durations.count as f64);
    }
}

fn request_labels(kind: &RequestKind) -> [(&'static str, &'static str); 5] {
    let version = if kind.resource.is_empty() {
        ""
    } else {
        Resource::version(kind.group)
    };
    [
        ("verb", kind.verb),
        ("group", kind.group),
        ("version", version),
        ("resource", kind.resource),
        ("subresource", kind.subresource),
    ]
}

#[allow(clippy::cast_precision_loss)]
fn render(state: &AppState) -> Result<String, ApiError> {
    let mut output = Output::default();
    let name = "konex_build_info";
    output.describe(name, "gauge", "The version of the server.");
    let labels = [
        ("version", VERSION),
        ("kubernetes_version", KUBERNETES_VERSION),
    ];
    output.value(name, &labels, 1.0);

    let name = "konex_component_healthy";
    output.describe(name, "gauge", "Whether a part of the server works.");
    for component in components(state)? {
        if component.state != State::Disabled {
            let value = f64::from(u8::from(component.state == State::Ok));
            output.value(name, &[("component", component.name)], value);
        }
    }
    let store = state.registry.store();
    let help = "The size of the database file.";
    let size = store.size()? as f64;
    output.single("konex_datastore_size_bytes", "gauge", help, size);
    let help = "The number of changes since the cluster was created.";
    let revision = store.revision() as f64;
    output.single("konex_datastore_revision", "counter", help, revision);
    let metric = "konex_certificate_expiration_timestamp_seconds";
    output.describe(
        metric,
        "gauge",
        "When the certificates of the server expire.",
    );
    let (expires, authority_expires) = {
        let certificates = state.certificates.borrow();
        (certificates.expires, certificates.authority_expires)
    };
    for (name, time) in [("ca", authority_expires), ("issued", expires)] {
        output.value(
            metric,
            &[("certificate", name)],
            time.unix_timestamp() as f64,
        );
    }
    if let Some(last) = state.snapshots.list()?.first() {
        let help = "When the latest snapshot of the database was made.";
        let time = last.time.unix_timestamp() as f64;
        output.single(
            "konex_datastore_snapshot_timestamp_seconds",
            "gauge",
            help,
            time,
        );
    }

    let telemetry = &state.telemetry;
    let name = "konex_controller_pass_duration_seconds";
    output.describe(name, "histogram", "How long all controllers need together.");
    output.durations(name, &[], &telemetry.passes());
    let name = "konex_controller_errors_total";
    output.describe(
        name,
        "counter",
        "Passes in which a controller failed because of the server.",
    );
    for (controller, count) in telemetry.errors() {
        output.value(name, &[("controller", controller)], count as f64);
    }

    let name = "apiserver_request_total";
    output.describe(name, "counter", "Requests to the API.");
    for ((kind, code), count) in telemetry.requests() {
        let code = code.to_string();
        let mut labels = request_labels(&kind).to_vec();
        labels.push(("code", &code));
        output.value(name, &labels, count as f64);
    }
    let name = "apiserver_request_duration_seconds";
    let help = "How long requests took, without watches and sessions.";
    output.describe(name, "histogram", help);
    for (kind, durations) in telemetry.durations() {
        output.durations(name, &request_labels(&kind), &durations);
    }

    describe_process(&mut output, telemetry.started().unix_timestamp() as f64);
    if let Some(reading) = state.meter.reading(OffsetDateTime::now_utc()) {
        let pods = Scope {
            resource: &PODS,
            namespace: None,
        };
        let (pods, _) = state.registry.list(&pods, &Filter::default())?;
        describe_usage(&mut output, &reading, &pods);
    }
    Ok(output.0)
}

/// The usual metrics about a process.
#[allow(clippy::cast_precision_loss)]
fn describe_process(output: &mut Output, started: f64) {
    let help = "When the process started, in seconds since 1970.";
    output.single("process_start_time_seconds", "gauge", help, started);
    let read = |file: &str| fs::read_to_string(format!("/proc/self/{file}")).unwrap_or_default();
    // The second field can contain spaces, but ends with the last parenthesis.
    let stat = read("stat");
    let fields: Vec<_> = stat
        .rsplit(')')
        .next()
        .unwrap_or_default()
        .split_ascii_whitespace()
        .collect();
    let field = |index: usize| fields.get(index)?.parse::<f64>().ok();
    if let (Some(user), Some(system)) = (field(11), field(12)) {
        let help = "The CPU time that the process used.";
        let seconds = (user + system) / 100.0;
        output.single("process_cpu_seconds_total", "counter", help, seconds);
    }
    let statm = read("statm");
    let pages = statm.split_ascii_whitespace().nth(1);
    if let Some(pages) = pages.and_then(|pages| pages.parse::<f64>().ok()) {
        let help = "The memory of the process.";
        let size = pages * page_size() as f64;
        output.single("process_resident_memory_bytes", "gauge", help, size);
    }
    if let Ok(entries) = fs::read_dir("/proc/self/fd") {
        let help = "The number of open files.";
        let count = entries.count() as f64;
        output.single("process_open_fds", "gauge", help, count);
    }
}

/// The counters of the node and its containers, with the names that the kubelet uses.
#[allow(clippy::cast_precision_loss)]
fn describe_usage(output: &mut Output, reading: &Reading, pods: &[Value]) {
    let seconds = |nanoseconds: u64| nanoseconds as f64 / 1e9;
    if let Some(node) = reading.node {
        let help = "The CPU time that the node used.";
        let used = seconds(node.cpu);
        output.single("node_cpu_usage_seconds_total", "counter", help, used);
        let help = "The memory that the node uses.";
        let memory = node.memory as f64;
        output.single("node_memory_working_set_bytes", "gauge", help, memory);
    }
    let pods: HashMap<_, _> = pods
        .iter()
        .map(|pod| (text(pod, &["metadata", "uid"]), pod))
        .collect();
    let containers: Vec<_> = reading
        .containers
        .iter()
        .filter_map(|container| {
            let pod = pods.get(container.pod.as_str())?;
            let labels = [
                ("namespace", text(pod, &["metadata", "namespace"])),
                ("pod", name(pod)),
                ("container", container.name.as_str()),
            ];
            Some((labels, container.counter))
        })
        .collect();
    let name = "container_cpu_usage_seconds_total";
    output.describe(name, "counter", "The CPU time that a container used.");
    for (labels, counter) in &containers {
        output.value(name, labels, seconds(counter.cpu));
    }
    let name = "container_memory_working_set_bytes";
    output.describe(name, "gauge", "The memory that a container uses.");
    for (labels, counter) in &containers {
        output.value(name, labels, counter.memory as f64);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::telemetry::Telemetry;

    #[test]
    fn values_follow_the_text_format() {
        let telemetry = Telemetry::default();
        for milliseconds in [1, 20, 60_000] {
            telemetry.count_pass(Duration::from_millis(milliseconds));
        }
        let mut output = Output::default();
        output.describe("a", "gauge", "Help.");
        output.value("a", &[("b", "c\"\\\n"), ("d", "")], 1.5);
        output.durations("p", &[("x", "y")], &telemetry.passes());
        let lines: Vec<_> = output.0.lines().collect();
        assert_eq!(
            lines[..5],
            [
                "# HELP a Help.",
                "# TYPE a gauge",
                r#"a{b="c\"\\\n",d=""} 1.5"#,
                r#"p_bucket{x="y",le="0.005"} 1"#,
                r#"p_bucket{x="y",le="0.025"} 2"#,
            ]
        );
        assert_eq!(
            lines[10..],
            [
                r#"p_bucket{x="y",le="30"} 2"#,
                r#"p_bucket{x="y",le="+Inf"} 3"#,
                r#"p_sum{x="y"} 60.021"#,
                r#"p_count{x="y"} 3"#,
            ]
        );
    }

    #[test]
    fn the_process_describes_itself() {
        let mut output = Output::default();
        describe_process(&mut output, 5.0);
        for name in [
            "process_start_time_seconds 5\n",
            "process_cpu_seconds_total ",
            "process_resident_memory_bytes ",
            "process_open_fds ",
        ] {
            assert!(output.0.contains(&format!("\n{name}")), "{name}");
        }
    }
}
