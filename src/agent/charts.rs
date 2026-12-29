//! Installs the charts that HelmCharts describe, with the Helm of the payload.

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::task::JoinSet;
use tokio::time::{sleep_until, timeout};
use tracing::{info, warn};

use super::{Error, blocking};
use crate::api::document::{at, is_deleting, items, name, now_timestamp, text};
use crate::api::{
    ApiError, FieldValidation, Filter, HELM_CHARTS, Part, PatchType, Registry, Scope,
};
use crate::controllers::changed_since;

/// Keeps a HelmChart until its release is gone.
const FINALIZER: &str = "helm.konex.dev/release";
/// How many programs run at the same time. Each needs up to about 100 MB of memory.
const LIMIT: usize = 2;
/// The pause after a failure, which doubles every time.
const FIRST_RETRY: Duration = Duration::from_secs(10);
const LAST_RETRY: Duration = Duration::from_secs(600);
/// How long Helm may take to stop after its own time limit.
const GRACE: Duration = Duration::from_secs(30);
/// Everything longer is of no use in a condition.
const MAX_MESSAGE: usize = 1024;
/// Helm gets no other variables of the server.
const VARIABLES: [&str; 8] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

#[derive(Clone)]
pub(super) struct Helm {
    pub registry: Arc<Registry>,
    pub program: PathBuf,
    /// For the repositories that Helm downloads.
    pub directory: PathBuf,
    pub kubeconfig: PathBuf,
}

/// What happened to a HelmChart before.
struct Failure {
    generation: i64,
    count: u32,
    /// When to try again.
    next: Instant,
}

fn generation(chart: &Value) -> i64 {
    let generation = at(chart, &["metadata", "generation"]).as_i64();
    generation.unwrap_or(0)
}

fn uid(chart: &Value) -> &str {
    text(chart, &["metadata", "uid"])
}

fn target(chart: &Value) -> &str {
    text(chart, &["spec", "targetNamespace"])
}

fn has_finalizer(chart: &Value) -> bool {
    items(at(chart, &["metadata", "finalizers"]))
        .iter()
        .any(|finalizer| finalizer == FINALIZER)
}

/// Whether there is something to do for a HelmChart.
fn is_pending(chart: &Value) -> bool {
    if is_deleting(chart) {
        return has_finalizer(chart);
    }
    let status = &chart["status"];
    let is_ready = items(&status["conditions"])
        .iter()
        .any(|condition| condition["type"] == "Ready" && condition["status"] == "True");
    !is_ready || status["observedGeneration"].as_i64() != Some(generation(chart))
}

/// Another HelmChart that manages the same release and existed before.
fn rival<'a>(chart: &Value, all: &'a [Value]) -> Option<&'a Value> {
    let key = |chart: &Value| {
        let created = text(chart, &["metadata", "creationTimestamp"]).to_owned();
        (created, uid(chart).to_owned())
    };
    let is_same = |other: &&Value| {
        name(other) == name(chart) && target(other) == target(chart) && key(other) < key(chart)
    };
    all.iter().find(is_same)
}

/// Install, change, and remove releases until something unexpected happens.
pub(super) async fn run(helm: Helm) -> Result<Infallible, Error> {
    let mut revisions = helm.registry.store().revisions();
    let mut failures: HashMap<String, Failure> = HashMap::new();
    // Dropping the set ends the programs.
    let mut tasks = JoinSet::new();
    // The UIDs and generations of the HelmCharts of the tasks.
    let mut running: HashMap<tokio::task::Id, (String, i64)> = HashMap::new();
    loop {
        let mut position = *revisions.borrow_and_update();
        let registry = helm.registry.clone();
        let charts = blocking(move || Ok(registry.list(&all(), &Filter::default())?.0)).await?;
        failures.retain(|uid, _| charts.iter().any(|chart| self::uid(chart) == uid));
        let mut wake: Option<Instant> = None;
        for chart in charts.iter().filter(|chart| is_pending(chart)) {
            let uid = uid(chart);
            if tasks.len() >= LIMIT || running.values().any(|(other, _)| other == uid) {
                continue;
            }
            if let Some(failure) = failures.get(uid)
                && failure.generation == generation(chart)
                && failure.next > Instant::now()
            {
                wake = Some(wake.map_or(failure.next, |wake| wake.min(failure.next)));
                continue;
            }
            let rival = rival(chart, &charts).map(|rival| {
                let namespace = text(rival, &["metadata", "namespace"]);
                format!("the HelmChart in the namespace {namespace} manages this release already")
            });
            let (helm, chart) = (helm.clone(), chart.clone());
            let key = (uid.to_owned(), generation(&chart));
            let task = tasks.spawn(async move { helm.process(&chart, rival).await });
            running.insert(task.id(), key);
        }
        let retry = async {
            match wake {
                Some(wake) => sleep_until(wake.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(retry);
        loop {
            tokio::select! {
                changed = revisions.changed() => {
                    changed?;
                    let (registry, after) = (helm.registry.clone(), position);
                    let check = move || changed_since(&registry, &[&HELM_CHARTS], after);
                    match tokio::task::spawn_blocking(check).await? {
                        Ok((false, current)) => position = current,
                        // Without the history, only a new pass can tell.
                        _ => break,
                    }
                }
                Some(result) = tasks.join_next_with_id() => {
                    let (id, succeeded) = match result {
                        Ok(result) => result,
                        Err(error) => (error.id(), false),
                    };
                    let Some((uid, generation)) = running.remove(&id) else {
                        break;
                    };
                    if succeeded {
                        failures.remove(&uid);
                        break;
                    }
                    let previous = failures.get(&uid);
                    let count = previous
                        .filter(|previous| previous.generation == generation)
                        .map_or(0, |previous| previous.count + 1);
                    let delay = FIRST_RETRY.saturating_mul(1 << count.min(10)).min(LAST_RETRY);
                    let next = Instant::now() + delay;
                    failures.insert(uid, Failure { generation, count, next });
                    break;
                }
                () = &mut retry => break,
            }
        }
    }
}

fn all() -> Scope {
    Scope {
        resource: &HELM_CHARTS,
        namespace: None,
    }
}

impl Helm {
    /// Do what a HelmChart asks for, and describe the result in it. Returns whether it worked.
    async fn process(&self, chart: &Value, rival: Option<String>) -> bool {
        let label = format!(
            "{}/{}",
            text(chart, &["metadata", "namespace"]),
            name(chart)
        );
        let result = match rival {
            // The other one still needs the release.
            Some(_) if is_deleting(chart) => self.release(chart).await,
            Some(message) => Err(message),
            None if is_deleting(chart) => match self.uninstall(chart).await {
                Ok(()) => self.release(chart).await,
                Err(error) => Err(error),
            },
            None => self.install(chart).await,
        };
        match &result {
            Ok(()) => info!("HelmChart {label} is up to date"),
            Err(error) => {
                warn!("HelmChart {label}: {error}");
                let status = json!({"conditions": [ready(chart, "False", "Failed", error)]});
                if let Err(error) = self
                    .patch(chart, Part::Status, json!({"status": status}))
                    .await
                {
                    warn!("cannot update HelmChart {label}: {error}");
                }
            }
        }
        result.is_ok()
    }

    async fn install(&self, chart: &Value) -> Result<(), String> {
        if !has_finalizer(chart) {
            let mut finalizers = items(at(chart, &["metadata", "finalizers"])).to_vec();
            finalizers.push(FINALIZER.into());
            // Fails if somebody else changed the list.
            let metadata = json!({
                "finalizers": finalizers,
                "resourceVersion": chart["metadata"]["resourceVersion"],
            });
            self.patch(chart, Part::Main, json!({"metadata": metadata}))
                .await?;
        }
        let progress = ready(chart, "Unknown", "Installing", "Helm installs the chart");
        let status = json!({"status": {"conditions": [progress]}});
        self.patch(chart, Part::Status, status).await?;
        self.recover(chart).await?;

        let spec = &chart["spec"];
        let mut arguments = vec!["upgrade", "--install", "--output=json", "--history-max=10"];
        for (option, field) in [("--repo", "repository"), ("--version", "version")] {
            if let Some(value) = spec[field].as_str() {
                arguments.extend([option, value]);
            }
        }
        if spec["createNamespace"] == true {
            arguments.push("--create-namespace");
        }
        // JSON is also YAML.
        arguments.extend(["--values=-", name(chart), text(spec, &["chart"])]);
        let values = match &spec["values"] {
            Value::Null => "{}".to_owned(),
            values => values.to_string(),
        };
        let output = self.helm(chart, &arguments, &values).await?;
        let release = json_in(&output);
        let metadata = at(&release, &["chart", "metadata"]);
        let status = json!({
            "observedGeneration": generation(chart),
            "revision": release["version"],
            "chartVersion": metadata["version"],
            "appVersion": metadata["appVersion"],
            "conditions": [ready(chart, "True", "Installed", "")],
        });
        self.patch(chart, Part::Status, json!({"status": status}))
            .await
    }

    /// Continue after Helm was interrupted. It refuses to change such releases.
    async fn recover(&self, chart: &Value) -> Result<(), String> {
        let arguments = ["status", name(chart), "--output=json"];
        let Ok(output) = self.helm(chart, &arguments, "").await else {
            // Usually there is no release. If it is something else, the installation also fails.
            return Ok(());
        };
        let release = json_in(&output);
        let state = text(&release, &["info", "status"]);
        if !state.starts_with("pending-") {
            return Ok(());
        }
        info!("the release {} is {state}, which is reversed", name(chart));
        if state == "pending-install" {
            return self.uninstall(chart).await;
        }
        let arguments = ["rollback", name(chart)];
        self.helm(chart, &arguments, "").await.map(drop)
    }

    async fn uninstall(&self, chart: &Value) -> Result<(), String> {
        let arguments = ["uninstall", name(chart), "--ignore-not-found"];
        self.helm(chart, &arguments, "").await.map(drop)
    }

    /// Let a deleted HelmChart disappear.
    async fn release(&self, chart: &Value) -> Result<(), String> {
        let finalizers = items(at(chart, &["metadata", "finalizers"])).iter();
        let others: Vec<_> = finalizers.filter(|other| *other != FINALIZER).collect();
        let metadata = json!({
            "finalizers": others,
            "resourceVersion": chart["metadata"]["resourceVersion"],
        });
        self.patch(chart, Part::Main, json!({"metadata": metadata}))
            .await
    }

    async fn patch(&self, chart: &Value, part: Part, mut patch: Value) -> Result<(), String> {
        patch["metadata"]["uid"] = chart["metadata"]["uid"].clone();
        let scope = Scope {
            namespace: Some(text(chart, &["metadata", "namespace"]).to_owned()),
            ..all()
        };
        let (registry, name) = (self.registry.clone(), name(chart).to_owned());
        let change = move || {
            let (kind, validation) = (PatchType::Merge, FieldValidation::Ignore);
            match registry.patch(&scope, &name, part, kind, &patch, validation) {
                // Somebody else removed it.
                Err(ApiError { code: 404, .. }) => Ok(()),
                result => result.map(drop),
            }
        };
        match tokio::task::spawn_blocking(change).await {
            Ok(result) => result.map_err(|error| error.message),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Run Helm for the release of a HelmChart. Returns its output.
    async fn helm(&self, chart: &Value, arguments: &[&str], input: &str) -> Result<String, String> {
        let seconds = at(chart, &["spec", "timeoutSeconds"]).as_u64();
        let limit = Duration::from_secs(seconds.unwrap_or(300));
        let mut command = Command::new(&self.program);
        command
            .args(arguments)
            .args(["--namespace", target(chart)])
            .env_clear()
            .env("HOME", &self.directory)
            .env("KUBECONFIG", &self.kubeconfig)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if arguments[0] != "status" {
            command.arg(format!("--timeout={}s", limit.as_secs()));
        }
        for variable in VARIABLES {
            if let Some(value) = std::env::var_os(variable) {
                command.env(variable, value);
            }
        }
        let run = async {
            let mut program = command.spawn()?;
            let stdin = program.stdin.take();
            let write = async {
                if let Some(mut stdin) = stdin {
                    // Helm says itself why it did not read everything.
                    let _ = stdin.write_all(input.as_bytes()).await;
                }
            };
            let ((), output) = tokio::join!(write, program.wait_with_output());
            output
        };
        let output = timeout(limit + GRACE, run)
            .await
            .map_err(|_| "Helm does not stop".to_owned())?
            .map_err(|error| format!("cannot run Helm: {error}"))?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        let message = String::from_utf8_lossy(&output.stderr);
        let message = message.trim().trim_start_matches("Error: ");
        if message.is_empty() {
            return Err(format!("Helm ended with {}", output.status));
        }
        Err(message.chars().take(MAX_MESSAGE).collect())
    }
}

/// The object in the output of Helm, which can start with messages about downloads. Null if there is
/// none, because Helm was successful nevertheless.
fn json_in(output: &str) -> Value {
    let mut lines = output.split_inclusive('\n');
    let mut start = 0;
    while let Some(line) = lines.next()
        && !line.starts_with('{')
    {
        start += line.len();
    }
    serde_json::from_str(&output[start..]).unwrap_or_default()
}

/// Describe the state. The time only changes with the status.
fn ready(chart: &Value, status: &str, reason: &str, message: &str) -> Value {
    let conditions = items(at(chart, &["status", "conditions"])).iter();
    let mut same = conditions
        .filter(|condition| condition["type"] == "Ready" && condition["status"] == status)
        .map(|condition| condition["lastTransitionTime"].clone());
    json!({
        "type": "Ready",
        "status": status,
        "reason": reason,
        "message": message,
        "observedGeneration": generation(chart),
        "lastTransitionTime": same.next().unwrap_or_else(|| now_timestamp().into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_of_helm_is_understood() {
        let object = "{\n  \"version\": 1\n}\n";
        assert_eq!(json_in(object)["version"], 1);
        let output = format!("Pulled: example.com/a:1\nDigest: sha256:0\n{object}");
        assert_eq!(json_in(&output)["version"], 1);
        assert_eq!(json_in(""), Value::Null);
        assert_eq!(json_in("done\n"), Value::Null);
    }

    #[test]
    fn charts_are_pending_until_their_state_is_known() {
        let chart = |generation: i64, observed: i64, status: &str| {
            json!({
                "metadata": {"generation": generation},
                "status": {
                    "observedGeneration": observed,
                    "conditions": [{"type": "Ready", "status": status}],
                },
            })
        };
        assert!(!is_pending(&chart(1, 1, "True")));
        assert!(is_pending(&chart(2, 1, "True")));
        assert!(is_pending(&chart(1, 1, "False")));
        assert!(is_pending(&json!({})));
        let mut deleted = chart(1, 1, "True");
        deleted["metadata"]["deletionTimestamp"] = "2026-01-01T00:00:00Z".into();
        assert!(!is_pending(&deleted));
        deleted["metadata"]["finalizers"] = json!([FINALIZER]);
        assert!(is_pending(&deleted));
    }

    #[test]
    fn the_first_chart_keeps_its_release() {
        let chart = |namespace: &str, created: &str| {
            json!({
                "metadata": {
                    "name": "web",
                    "namespace": namespace,
                    "uid": namespace,
                    "creationTimestamp": created,
                },
                "spec": {"targetNamespace": "web"},
            })
        };
        let all = [chart("b", "2"), chart("a", "1"), chart("c", "2")];
        assert_eq!(rival(&all[1], &all), None);
        assert_eq!(rival(&all[0], &all), Some(&all[1]));
        let mut other = all[2].clone();
        other["spec"]["targetNamespace"] = "other".into();
        assert_eq!(rival(&other, &all), None);
    }
}
