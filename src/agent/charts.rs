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
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{sleep_until, timeout};
use tracing::{info, warn};

use super::{Error, blocking};
use crate::api::document::{at, is_deleting, items, name, now_timestamp, text};
use crate::api::{
    ApiError, FieldValidation, Filter, HELM_CHARTS, NAMESPACES, Part, PatchType, Registry, SECRETS,
    Scope,
};
use crate::controllers::changed_since;

/// Keeps a HelmChart until its release is gone.
const FINALIZER: &str = "helm.kubelik.dev/release";
/// How many programs run at the same time. Each needs up to about 100 MB of memory.
const LIMIT: usize = 2;
/// The pause after a failure, which doubles every time.
const FIRST_RETRY: Duration = Duration::from_secs(10);
const LAST_RETRY: Duration = Duration::from_secs(600);
/// Helm applies its time limit to each step, such as a hook. No chart has this many slow ones.
const MAX_STEPS: u32 = 10;
/// Marks releases that kubelik installed or changed. Only these are repaired without asking.
const OWN_LABEL: &str = "helm.kubelik.dev/managed";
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
    /// The address of the API server, which is never behind a proxy.
    pub host: String,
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
    // The finalizer disappears if somebody replaces the object.
    !has_finalizer(chart) || !is_current(chart)
}

/// Whether the release is what the HelmChart asks for.
fn is_current(chart: &Value) -> bool {
    let status = &chart["status"];
    let is_ready = items(&status["conditions"])
        .iter()
        .any(|condition| condition["type"] == "Ready" && condition["status"] == "True");
    is_ready && status["observedGeneration"].as_i64() == Some(generation(chart))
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
    let mut handles: HashMap<tokio::task::Id, AbortHandle> = HashMap::new();
    loop {
        let mut position = *revisions.borrow_and_update();
        let registry = helm.registry.clone();
        let charts = blocking(move || Ok(registry.list(&all(), &Filter::default())?.0)).await?;
        failures.retain(|uid, _| charts.iter().any(|chart| self::uid(chart) == uid));
        // What is not wanted anymore does not have to be complete.
        for (id, (uid, before)) in &running {
            let is_gone = |chart: &&Value| {
                self::uid(chart) == uid && is_deleting(chart) && generation(chart) != *before
            };
            if charts.iter().any(|chart| is_gone(&chart))
                && let Some(handle) = handles.get(id)
            {
                handle.abort();
            }
        }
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
            handles.insert(task.id(), task);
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
                    handles.remove(&id);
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
            None if is_deleting(chart) => match self.uninstall(chart, false).await {
                Ok(()) => self.release(chart).await,
                Err(error) => Err(error),
            },
            None if is_current(chart) => self.hold(chart).await,
            None => self.install(chart).await,
        };
        match &result {
            Ok(()) => info!("HelmChart {label} is up to date"),
            Err(error) => {
                warn!("HelmChart {label}: {error}");
                let status = json!({"conditions": [ready(chart, "False", "Failed", error)]});
                let patch = self.patch(chart, Part::Status, json!({"status": status}));
                if let Err(error) = ignore_missing(patch.await) {
                    warn!("cannot update HelmChart {label}: {error}");
                }
            }
        }
        result.is_ok()
    }

    /// Keep a HelmChart until its release is gone.
    async fn hold(&self, chart: &Value) -> Result<(), String> {
        if has_finalizer(chart) {
            return Ok(());
        }
        let mut finalizers = items(at(chart, &["metadata", "finalizers"])).to_vec();
        finalizers.push(FINALIZER.into());
        // Fails if somebody else changed the list.
        let metadata = json!({
            "finalizers": finalizers,
            "resourceVersion": chart["metadata"]["resourceVersion"],
        });
        let patch = self.patch(chart, Part::Main, json!({"metadata": metadata}));
        patch.await.map_err(|error| error.message)
    }

    async fn install(&self, chart: &Value) -> Result<(), String> {
        self.hold(chart).await?;
        let progress = ready(chart, "Unknown", "Installing", "Helm installs the chart");
        let status = json!({"status": {"conditions": [progress]}});
        let patch = self.patch(chart, Part::Status, status).await;
        patch.map_err(|error| error.message)?;
        self.recover(chart).await?;

        let spec = &chart["spec"];
        let label = format!("--labels={OWN_LABEL}=true");
        let mut arguments = vec!["upgrade", "--install", "--output=json", "--history-max=10"];
        arguments.push(&label);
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
        let patch = self.patch(chart, Part::Status, json!({"status": status}));
        ignore_missing(patch.await)
    }

    /// Repair a release that Helm refuses to change, or that it would not install completely.
    async fn recover(&self, chart: &Value) -> Result<(), String> {
        let registry = self.registry.clone();
        let (release, namespace) = (name(chart).to_owned(), target(chart).to_owned());
        let revisions = move || {
            let scope = Scope {
                resource: &SECRETS,
                namespace: Some(namespace),
            };
            let labels = format!("owner=helm,name={release}");
            let filter = Filter::parse(&SECRETS, &labels, "")?;
            Ok(registry.list(&scope, &filter)?.0)
        };
        let revisions = blocking(revisions)
            .await
            .map_err(|error| error.to_string())?;
        let (state, repair) = repair_of(&revisions);
        match repair {
            Repair::Nothing => Ok(()),
            Repair::Refuse => Err(format!(
                "the release is {state} because of another Helm command; wait for it, or repair the \
                 release with \"helm rollback\" or \"helm uninstall\""
            )),
            Repair::Uninstall => {
                info!("the release {} is {state}, and starts again", name(chart));
                // Its hooks can depend on what is missing.
                self.uninstall(chart, true).await
            }
            Repair::Rollback => {
                info!("the release {} is {state}, which is reversed", name(chart));
                let arguments = ["rollback", name(chart)];
                self.helm(chart, &arguments, "").await.map(drop)
            }
        }
    }

    async fn uninstall(&self, chart: &Value, without_hooks: bool) -> Result<(), String> {
        let (registry, namespace) = (self.registry.clone(), target(chart).to_owned());
        let is_leaving = move || {
            let scope = Scope {
                resource: &NAMESPACES,
                namespace: None,
            };
            let namespace = registry.get(&scope, &namespace);
            Ok(namespace.is_ok_and(|namespace| is_deleting(&namespace)))
        };
        let is_leaving = blocking(is_leaving)
            .await
            .map_err(|error| error.to_string())?;
        let mut arguments = vec!["uninstall", name(chart), "--ignore-not-found"];
        // Nothing can be created in such a namespace, which hooks need.
        if without_hooks || is_leaving {
            arguments.push("--no-hooks");
        }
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
        let patch = self.patch(chart, Part::Main, json!({"metadata": metadata}));
        ignore_missing(patch.await)
    }

    async fn patch(&self, chart: &Value, part: Part, mut patch: Value) -> Result<(), ApiError> {
        patch["metadata"]["uid"] = chart["metadata"]["uid"].clone();
        let scope = Scope {
            namespace: Some(text(chart, &["metadata", "namespace"]).to_owned()),
            ..all()
        };
        let (registry, name) = (self.registry.clone(), name(chart).to_owned());
        let change = move || {
            let (kind, validation) = (PatchType::Merge, FieldValidation::Ignore);
            let result = registry.patch(&scope, &name, part, kind, &patch, validation);
            result.map(drop)
        };
        let result = tokio::task::spawn_blocking(change).await;
        result.unwrap_or_else(|error| Err(ApiError::internal(&error)))
    }

    /// Run Helm for the release of a HelmChart. Returns its output.
    async fn helm(&self, chart: &Value, arguments: &[&str], input: &str) -> Result<String, String> {
        let seconds = at(chart, &["spec", "timeoutSeconds"]).as_u64();
        let limit = Duration::from_secs(seconds.unwrap_or(300));
        let limit_argument = format!("--timeout={}s", limit.as_secs());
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
        command.arg(limit_argument);
        for variable in VARIABLES {
            let mut value = std::env::var_os(variable);
            if variable.eq_ignore_ascii_case("NO_PROXY") {
                let value = value.get_or_insert_default();
                if !value.is_empty() {
                    value.push(",");
                }
                value.push(&self.host);
            }
            if let Some(value) = value {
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
        let output = timeout(limit * MAX_STEPS, run)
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

/// What has to happen before a release can change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Repair {
    Nothing,
    /// Remove it, so that it is installed with all hooks.
    Uninstall,
    /// Go back to the last revision that worked.
    Rollback,
    /// Somebody else is responsible.
    Refuse,
}

/// Decide what to do with a release depending on the Secrets in which Helm stores its revisions.
/// Also returns the state of the last one.
fn repair_of(revisions: &[Value]) -> (&str, Repair) {
    fn label<'a>(secret: &'a Value, key: &str) -> &'a str {
        text(secret, &["metadata", "labels", key])
    }
    let number = |secret: &&Value| label(secret, "version").parse::<u64>().unwrap_or(0);
    let Some(last) = revisions.iter().max_by_key(number) else {
        return ("", Repair::Nothing);
    };
    let state = label(last, "status");
    let mut all = revisions.iter().map(|secret| label(secret, "status"));
    let has_worked = all.any(|state| ["deployed", "superseded"].contains(&state));
    let repair = match state {
        "pending-upgrade" | "pending-rollback" if has_worked => Repair::Rollback,
        "pending-install" | "pending-upgrade" | "pending-rollback" | "uninstalling" => {
            Repair::Uninstall
        }
        // Another attempt would be an upgrade, which skips the hooks for installations.
        "failed" if !has_worked => Repair::Uninstall,
        _ => Repair::Nothing,
    };
    let is_own = label(last, OWN_LABEL) == "true";
    match repair {
        Repair::Uninstall | Repair::Rollback if !is_own => (state, Repair::Refuse),
        repair => (state, repair),
    }
}

/// Somebody else can remove a HelmChart at any time.
fn ignore_missing(result: Result<(), ApiError>) -> Result<(), String> {
    match result {
        Err(error) if error.code != 404 => Err(error.message),
        _ => Ok(()),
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
                "metadata": {"generation": generation, "finalizers": [FINALIZER]},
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
        assert!(is_pending(&deleted));
        deleted["metadata"]["finalizers"] = json!([]);
        assert!(!is_pending(&deleted));
        let mut replaced = chart(1, 1, "True");
        replaced["metadata"]["finalizers"] = json!([]);
        assert!(is_pending(&replaced) && is_current(&replaced));
    }

    #[test]
    fn releases_are_repaired_depending_on_their_history() {
        let secrets = |own: &str, states: &[&str]| -> Vec<_> {
            let states = states.iter().enumerate();
            let secrets = states.map(|(index, state)| {
                let version = (index + 9).to_string();
                json!({"metadata": {"labels": {
                    "status": state, "version": version, OWN_LABEL: own,
                }}})
            });
            // The order of names is another one.
            secrets.rev().collect()
        };
        for (states, expected) in [
            (&[][..], Repair::Nothing),
            (&["deployed"], Repair::Nothing),
            (&["superseded", "deployed", "failed"], Repair::Nothing),
            (&["uninstalled"], Repair::Nothing),
            (&["failed"], Repair::Uninstall),
            (&["failed", "failed"], Repair::Uninstall),
            (&["pending-install"], Repair::Uninstall),
            (&["failed", "pending-upgrade"], Repair::Uninstall),
            (&["deployed", "uninstalling"], Repair::Uninstall),
            (&["deployed", "pending-upgrade"], Repair::Rollback),
            (
                &["superseded", "deployed", "pending-rollback"],
                Repair::Rollback,
            ),
        ] {
            assert_eq!(
                repair_of(&secrets("true", states)).1,
                expected,
                "{states:?}"
            );
            let foreign = if expected == Repair::Nothing {
                expected
            } else {
                Repair::Refuse
            };
            assert_eq!(repair_of(&secrets("", states)).1, foreign, "{states:?}");
        }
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
