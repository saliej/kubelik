//! Pod Security: labels of a namespace limit what Pods in it can do.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use tracing::info;

use super::admission::Attributes;
use super::document::{at, items, name, text};
use super::error::Cause;
use super::resource::{
    CRON_JOBS, DAEMON_SETS, DEPLOYMENTS, JOBS, NAMESPACES, POD_TEMPLATES, PODS, REPLICA_SETS,
    REPLICATION_CONTROLLERS, Resource, STATEFUL_SETS,
};
use super::{ApiError, Filter, Registry, Scope};

const PREFIX: &str = "pod-security.kubernetes.io/";
/// The checks do not change after this version of Kubernetes, 1.37.
const LATEST: u32 = 37;
/// Pods that are checked when the labels of a namespace change.
const MAX_PODS: usize = 3000;

/// From the least to the most strict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Privileged,
    Baseline,
    Restricted,
}

/// What Pods have to fulfil.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rule {
    level: Level,
    /// The minor version of Kubernetes. `None` is the latest one.
    version: Option<u32>,
}

impl std::fmt::Display for Rule {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let level = match self.level {
            Level::Privileged => "privileged",
            Level::Baseline => "baseline",
            Level::Restricted => "restricted",
        };
        match self.version {
            Some(version) => write!(formatter, "{level}:v1.{version}"),
            None => write!(formatter, "{level}:latest"),
        }
    }
}

/// The rules of a namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Policy {
    enforce: Rule,
    audit: Rule,
    warn: Rule,
}

impl Policy {
    /// Read the labels of a namespace. There is always a policy, even if a label is wrong.
    fn read(namespace: &Value) -> (Self, Vec<Cause>) {
        let labels = at(namespace, &["metadata", "labels"]);
        let mut causes = Vec::new();
        let mut read = |mode: &str, fallback| {
            let mut rule = Rule {
                level: Level::Privileged,
                version: None,
            };
            let mut refuse = |key: &str, value: &Value, detail| {
                let field = format!("metadata.labels[{key}]");
                causes.push(Cause::invalid(field, value, detail));
            };
            let key = format!("{PREFIX}{mode}");
            let level = labels.get(&key);
            if let Some(value) = level {
                rule.level = parse_level(value).unwrap_or_else(|| {
                    let detail = "must be one of privileged, baseline, restricted";
                    refuse(&key, value, detail);
                    fallback
                });
            }
            let key = format!("{PREFIX}{mode}-version");
            let version = labels.get(&key);
            if let Some(value) = version {
                rule.version = parse_version(value).unwrap_or_else(|| {
                    refuse(&key, value, "must be \"latest\" or \"v1.x\"");
                    None
                });
            }
            let is_valid = level.is_none_or(|level| parse_level(level).is_some());
            (rule, level.is_some(), version.is_some(), is_valid)
        };
        let (enforce, _, _, is_valid) = read("enforce", Level::Restricted);
        let (audit, ..) = read("audit", Level::Privileged);
        let (mut warn, has_level, has_version, _) = read("warn", Level::Privileged);
        if !has_level && is_valid && enforce.level > warn.level {
            warn.level = enforce.level;
            if !has_version {
                warn.version = enforce.version;
            }
        }
        let policy = Self {
            enforce,
            audit,
            warn,
        };
        (policy, causes)
    }
}

fn parse_level(value: &Value) -> Option<Level> {
    match value.as_str()? {
        "privileged" => Some(Level::Privileged),
        "baseline" => Some(Level::Baseline),
        "restricted" => Some(Level::Restricted),
        _ => None,
    }
}

fn parse_version(value: &Value) -> Option<Option<u32>> {
    let value = value.as_str()?;
    if value == "latest" {
        return Some(None);
    }
    let minor = value.strip_prefix("v1.")?;
    let is_number = minor.bytes().all(|byte| byte.is_ascii_digit());
    let is_number = is_number && (minor == "0" || !minor.starts_with('0'));
    is_number.then(|| minor.parse().ok()).flatten().map(Some)
}

/// Where the Pod is in objects that create Pods.
fn template(resource: &Resource, object: &Value) -> Option<Value> {
    let path: &[&str] = if resource.is(&CRON_JOBS) {
        &["spec", "jobTemplate", "spec", "template"]
    } else if resource.is(&POD_TEMPLATES) {
        &["template"]
    } else {
        &["spec", "template"]
    };
    let template = at(object, path);
    // It is optional in a ReplicationController.
    template["spec"].is_object().then(|| template.clone())
}

fn creates_pods(resource: &Resource) -> bool {
    [
        &POD_TEMPLATES,
        &REPLICATION_CONTROLLERS,
        &REPLICA_SETS,
        &DEPLOYMENTS,
        &STATEFUL_SETS,
        &DAEMON_SETS,
        &JOBS,
        &CRON_JOBS,
    ]
    .into_iter()
    .any(|other| resource.is(other))
}

/// Whether Pod Security looks at this kind of request.
fn is_relevant(request: &Attributes) -> bool {
    let resource = request.scope.resource;
    ["CREATE", "UPDATE"].contains(&request.operation)
        && request.kind.is_none()
        && match request.subresource {
            "" => resource.is(&PODS) || resource.is(&NAMESPACES) || creates_pods(resource),
            "ephemeralcontainers" => resource.is(&PODS),
            _ => false,
        }
}

/// Only new images and containers can change what a present Pod does.
fn is_significant(new: &Value, old: &Value) -> bool {
    let containers = |pod: &Value, key: &str| -> Vec<(String, String)> {
        let containers = items(at(pod, &["spec", key])).iter();
        containers
            .map(|container| {
                let get = |key| text(container, &[key]).to_owned();
                (get("name"), get("image"))
            })
            .collect()
    };
    let images = |pod, key| -> Vec<_> {
        let containers = containers(pod, key).into_iter();
        containers.map(|(_, image)| image).collect()
    };
    let ephemeral = |pod| containers(pod, "ephemeralContainers");
    ["containers", "initContainers"]
        .into_iter()
        .any(|key| images(new, key) != images(old, key))
        || ephemeral(new)
            .iter()
            .any(|container| !ephemeral(old).contains(container))
}

impl Registry {
    fn namespace_object(&self, name: &str) -> Result<Value, ApiError> {
        let scope = Scope {
            resource: &NAMESPACES,
            namespace: None,
        };
        self.get(&scope, name)
    }

    /// Whether Pod Security could refuse a request. This is cheap.
    pub(super) fn has_pod_security(&self, request: &Attributes) -> bool {
        if !is_relevant(request) {
            return false;
        }
        if request.scope.resource.is(&NAMESPACES) {
            return true;
        }
        let namespace = self.namespace_object(request.namespace());
        // A missing namespace is found later.
        namespace.is_ok_and(|namespace| {
            let labels = at(&namespace, &["metadata", "labels"]).as_object();
            labels.is_some_and(|labels| labels.keys().any(|key| key.starts_with(PREFIX)))
        })
    }

    /// Check a request against the rules of its namespace.
    pub(super) fn secure_pods(
        &self,
        request: &Attributes,
        object: Option<&Value>,
        warnings: &mut Vec<String>,
    ) -> Result<(), ApiError> {
        let (true, Some(object)) = (is_relevant(request), object) else {
            return Ok(());
        };
        let resource = request.scope.resource;
        if resource.is(&NAMESPACES) {
            return self.check_labels(request, object, warnings);
        }
        let is_pod = resource.is(&PODS);
        if is_pod && request.old.is_some_and(|old| !is_significant(object, old)) {
            return Ok(());
        }
        let (policy, causes) = Policy::read(&self.namespace_object(request.namespace())?);
        if let Some(cause) = causes.first() {
            info!(
                "namespace {:?}: {}: {}",
                request.namespace(),
                cause.field,
                cause.message
            );
        }
        let template = (!is_pod).then(|| template(resource, object)).flatten();
        let pod = match &template {
            Some(template) => template,
            None if is_pod => object,
            None => return Ok(()),
        };
        let describe = |rule: Rule| {
            let problems = check(rule, pod);
            let problems = problems.iter().map(Problem::to_string).collect::<Vec<_>>();
            (!problems.is_empty())
                .then(|| format!("PodSecurity \"{rule}\": {}", problems.join(", ")))
        };
        let notes = &self.requester.notes;
        if is_pod {
            let rule = policy.enforce.to_string();
            notes.annotate(format!("{PREFIX}enforce-policy"), rule);
        }
        // Others only get warnings, because their Pods are checked anyway.
        if is_pod && let Some(problem) = describe(policy.enforce) {
            let detail = format!("violates {problem}");
            return Err(ApiError::forbidden(resource, request.name, &detail));
        }
        if let Some(problem) = describe(policy.audit) {
            let path = format!("{}/{}", request.namespace(), request.name);
            info!("{} {path} would violate {problem}", resource.plural);
            let violations = format!("would violate {problem}");
            notes.annotate(format!("{PREFIX}audit-violations"), violations);
        }
        if let Some(problem) = describe(policy.warn) {
            warnings.push(format!("would violate {problem}"));
        }
        Ok(())
    }

    /// Check the labels of a namespace, and warn about Pods in it that they would refuse.
    fn check_labels(
        &self,
        request: &Attributes,
        namespace: &Value,
        warnings: &mut Vec<String>,
    ) -> Result<(), ApiError> {
        let (new, causes) = Policy::read(namespace);
        let old = request.old.map(Policy::read);
        let describe = |causes: &[Cause]| -> Vec<_> {
            let causes = causes.iter();
            causes
                .map(|cause| (cause.field.clone(), cause.message.clone()))
                .collect()
        };
        // A wrong label must not prevent all other changes.
        let has_same = old
            .as_ref()
            .is_some_and(|(_, old)| describe(old) == describe(&causes));
        if !causes.is_empty() && !has_same {
            return Err(ApiError::invalid(&NAMESPACES, request.name, causes));
        }
        let Some((old, _)) = old else {
            return Ok(());
        };
        let (rule, old) = (new.enforce, old.enforce);
        let is_relaxed = rule.version == old.version && rule.level <= old.level;
        if rule.level == Level::Privileged || is_relaxed {
            return Ok(());
        }
        let scope = Scope {
            resource: &PODS,
            namespace: Some(request.name.to_owned()),
        };
        let (pods, _) = self.list(&scope, &Filter::default())?;
        if pods.len() > MAX_PODS {
            warnings.push(format!(
                "new PodSecurity enforce level only checked against the first {MAX_PODS} of {} \
                 existing pods",
                pods.len()
            ));
        }
        // The list is sorted by name.
        let mut problems: BTreeMap<String, (&str, usize)> = BTreeMap::new();
        for pod in pods.iter().take(MAX_PODS) {
            let reasons: Vec<_> = check(rule, pod)
                .iter()
                .map(|problem| problem.reason)
                .collect();
            if !reasons.is_empty() {
                let entry = problems.entry(reasons.join(", "));
                entry.or_insert((name(pod), 0)).1 += 1;
            }
        }
        if problems.is_empty() {
            return Ok(());
        }
        warnings.push(format!(
            "existing pods in namespace {:?} violate the new PodSecurity enforce level \"{rule}\"",
            request.name
        ));
        let mut problems: Vec<_> = problems
            .into_iter()
            .map(|(reasons, (name, count))| match count {
                1 => format!("{name}: {reasons}"),
                2 => format!("{name} (and 1 other pod): {reasons}"),
                _ => format!("{name} (and {} other pods): {reasons}", count - 1),
            })
            .collect();
        problems.sort();
        warnings.append(&mut problems);
        Ok(())
    }
}

/// Why a check refuses a Pod.
#[derive(Debug)]
struct Problem {
    reason: &'static str,
    detail: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} ({})", self.reason, self.detail)
    }
}

fn problem(reason: &'static str, detail: String) -> Option<Problem> {
    Some(Problem { reason, detail })
}

/// Check a Pod or a template against a rule. The order and the messages are those of upstream.
fn check(rule: Rule, pod: &Value) -> Vec<Problem> {
    if rule.level == Level::Privileged {
        return Vec::new();
    }
    let version = rule.version.unwrap_or(LATEST).min(LATEST);
    let is_restricted = rule.level == Level::Restricted;
    let pod = Pod::new(pod);
    // Some checks have a stricter version, which replaces them.
    let mut problems = vec![app_armor(&pod)];
    if !(is_restricted && version >= 22) {
        problems.push(added_capabilities(&pod));
    }
    problems.push(host_namespaces(&pod));
    if !is_restricted {
        problems.push(host_paths(&pod));
    }
    problems.push(host_ports(&pod));
    if version >= 34 {
        problems.push(hosts_of_probes(&pod));
    }
    problems.push(privileged(&pod));
    let has_users = version >= 35 && pod.has_own_users();
    if !(is_restricted && version >= 35 || has_users) {
        problems.push(proc_mount(&pod));
    }
    problems.push(selinux(&pod, version));
    if version < 19 {
        problems.push(seccomp_annotations(&pod));
    } else if !is_restricted {
        problems.push(seccomp(&pod, false));
    }
    problems.push(sysctls(&pod, version));
    problems.push(windows_host_process(&pod));
    if is_restricted {
        let is_exempt = version >= 25 && pod.is_windows();
        if version >= 8 && !is_exempt {
            problems.push(privilege_escalation(&pod));
        }
        if version >= 22 && !is_exempt {
            problems.push(capabilities(&pod));
        }
        if version >= 35 {
            problems.push(proc_mount(&pod));
        }
        problems.push(volumes(&pod));
        if !has_users {
            problems.push(non_root(&pod));
            if version >= 23 {
                problems.push(root_user(&pod));
            }
        }
        if version >= 19 && !is_exempt {
            problems.push(seccomp(&pod, true));
        }
    }
    problems.into_iter().flatten().collect()
}

struct Pod<'a> {
    object: &'a Value,
    spec: &'a Value,
    containers: Vec<Container<'a>>,
}

#[derive(Clone, Copy)]
struct Container<'a> {
    name: &'a str,
    fields: &'a Value,
    security: &'a Value,
}

impl<'a> Pod<'a> {
    fn new(object: &'a Value) -> Self {
        let spec = &object["spec"];
        let containers = ["initContainers", "containers", "ephemeralContainers"]
            .into_iter()
            .flat_map(|key| items(&spec[key]));
        Self {
            object,
            spec,
            containers: containers
                .map(|fields| Container {
                    name: text(fields, &["name"]),
                    fields,
                    security: &fields["securityContext"],
                })
                .collect(),
        }
    }

    fn security(&self) -> &'a Value {
        &self.spec["securityContext"]
    }

    fn annotations(&self) -> impl Iterator<Item = (&'a str, &'a str)> {
        let annotations = at(self.object, &["metadata", "annotations"]).as_object();
        let annotations = annotations.into_iter().flatten();
        annotations.map(|(key, value)| (&**key, value.as_str().unwrap_or_default()))
    }

    fn is_windows(&self) -> bool {
        at(self.spec, &["os", "name"]) == "windows"
    }

    /// Whether root in the Pod is not root on the host.
    fn has_own_users(&self) -> bool {
        self.spec["hostUsers"] == false
    }

    /// The names of containers that fulfil a condition.
    fn select(&self, mut condition: impl FnMut(&Container<'a>) -> bool) -> Vec<&'a str> {
        let containers = self.containers.iter();
        let selected = containers.filter(|container| condition(container));
        selected.map(|container| container.name).collect()
    }
}

fn quote<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let names: Vec<_> = names
        .into_iter()
        .map(|name| format!("\"{name}\""))
        .collect();
    names.join(", ")
}

/// For example `containers "a", "b"`.
fn count(noun: &str, names: &[&str]) -> String {
    let ending = if names.len() == 1 { "" } else { "s" };
    format!("{noun}{ending} {}", quote(names.iter().copied()))
}

/// Who has a wrong value, for example `pod and container "a"`. `None` if nobody has.
fn setters(is_pod: bool, containers: &[&str]) -> Option<String> {
    match (is_pod, containers.is_empty()) {
        (true, true) => Some("pod".to_owned()),
        (true, false) => Some(format!("pod and {}", count("container", containers))),
        (false, false) => Some(count("container", containers)),
        (false, true) => None,
    }
}

/// Find who has a profile of a type that is not allowed, and which types these are.
fn wrong_profiles<'a>(pod: &Pod<'a>, key: &str) -> (bool, Vec<&'a str>, BTreeSet<&'a str>) {
    let mut types = BTreeSet::new();
    let mut is_wrong = |security: &'a Value| {
        let profile = &security[key];
        let kind = text(profile, &["type"]);
        let is_wrong = profile.is_object() && !["RuntimeDefault", "Localhost"].contains(&kind);
        if is_wrong {
            types.insert(kind);
        }
        is_wrong
    };
    let is_pod = is_wrong(pod.security());
    let containers = pod.select(|container| is_wrong(container.security));
    (is_pod, containers, types)
}

fn app_armor(pod: &Pod) -> Option<Problem> {
    let (is_pod, containers, types) = wrong_profiles(pod, "appArmorProfile");
    let mut setters: Vec<_> = setters(is_pod, &containers).into_iter().collect();
    let mut values: Vec<_> = types.into_iter().map(str::to_owned).collect();
    let mut annotations: Vec<_> = pod
        .annotations()
        .filter(|(key, value)| {
            key.starts_with("container.apparmor.security.beta.kubernetes.io/")
                && !(["", "runtime/default"].contains(value) || value.starts_with("localhost/"))
        })
        .map(|(key, value)| format!("{key}={value:?}"))
        .collect();
    if !annotations.is_empty() {
        let is_one = annotations.len() == 1;
        setters.push(if is_one { "annotation" } else { "annotations" }.to_owned());
        annotations.sort();
        values.append(&mut annotations);
    }
    if setters.is_empty() {
        return None;
    }
    let reason = match values.len() {
        1 => "forbidden AppArmor profile",
        _ => "forbidden AppArmor profiles",
    };
    let detail = format!(
        "{} must not set AppArmor profile type to {}",
        setters.join(" and "),
        quote(values.iter().map(String::as_str))
    );
    problem(reason, detail)
}

/// Find containers that add capabilities which are not allowed.
fn wrong_capabilities<'a>(pod: &Pod<'a>, allowed: &[&str]) -> (Vec<&'a str>, BTreeSet<&'a str>) {
    let mut wrong = BTreeSet::new();
    let containers = pod.select(|container| {
        let added = items(at(container.security, &["capabilities", "add"]));
        let added = added.iter().filter_map(Value::as_str);
        let before: Vec<_> = added.filter(|name| !allowed.contains(name)).collect();
        wrong.extend(&before);
        !before.is_empty()
    });
    (containers, wrong)
}

fn describe_capabilities(containers: &[&str], wrong: BTreeSet<&str>) -> String {
    format!(
        "{} must not include {} in securityContext.capabilities.add",
        count("container", containers),
        quote(wrong)
    )
}

fn added_capabilities(pod: &Pod) -> Option<Problem> {
    let allowed = [
        "AUDIT_WRITE",
        "CHOWN",
        "DAC_OVERRIDE",
        "FOWNER",
        "FSETID",
        "KILL",
        "MKNOD",
        "NET_BIND_SERVICE",
        "SETFCAP",
        "SETGID",
        "SETPCAP",
        "SETUID",
        "SYS_CHROOT",
    ];
    let (containers, wrong) = wrong_capabilities(pod, &allowed);
    if containers.is_empty() {
        return None;
    }
    let detail = describe_capabilities(&containers, wrong);
    problem("non-default capabilities", detail)
}

fn host_namespaces(pod: &Pod) -> Option<Problem> {
    let used: Vec<_> = ["hostNetwork", "hostPID", "hostIPC"]
        .into_iter()
        .filter(|key| pod.spec[key] == true)
        .map(|key| format!("{key}=true"))
        .collect();
    if used.is_empty() {
        return None;
    }
    problem("host namespaces", used.join(", "))
}

fn host_paths(pod: &Pod) -> Option<Problem> {
    let volumes = items(&pod.spec["volumes"]).iter();
    let volumes = volumes.filter(|volume| volume["hostPath"].is_object());
    let names: Vec<_> = volumes.map(|volume| text(volume, &["name"])).collect();
    if names.is_empty() {
        return None;
    }
    problem("hostPath volumes", count("volume", &names))
}

fn host_ports(pod: &Pod) -> Option<Problem> {
    // Upstream sorts them as text.
    let mut used = BTreeSet::new();
    let containers = pod.select(|container| {
        let ports = items(&container.fields["ports"]).iter();
        let ports = ports.filter_map(|port| port["hostPort"].as_i64());
        let ports: Vec<_> = ports.filter(|port| *port != 0).collect();
        used.extend(ports.iter().map(i64::to_string));
        !ports.is_empty()
    });
    if containers.is_empty() {
        return None;
    }
    let detail = format!(
        "{} {} {} {}",
        count("container", &containers),
        if containers.len() == 1 { "uses" } else { "use" },
        if used.len() == 1 {
            "hostPort"
        } else {
            "hostPorts"
        },
        used.into_iter().collect::<Vec<_>>().join(", ")
    );
    problem("hostPort", detail)
}

fn hosts_of_probes(pod: &Pod) -> Option<Problem> {
    let mut hosts = BTreeSet::new();
    let mut containers = pod.select(|container| {
        let paths = [
            &["livenessProbe"][..],
            &["readinessProbe"],
            &["startupProbe"],
            &["lifecycle", "postStart"],
            &["lifecycle", "preStop"],
        ];
        let handlers = paths.into_iter().map(|path| at(container.fields, path));
        let used = handlers
            .flat_map(|handler| ["httpGet", "tcpSocket"].map(|key| text(handler, &[key, "host"])));
        let used: Vec<_> = used.filter(|host| !host.is_empty()).collect();
        hosts.extend(&used);
        !used.is_empty()
    });
    if containers.is_empty() {
        return None;
    }
    containers.sort_unstable();
    let ending = if hosts.len() == 1 { "" } else { "s" };
    let detail = format!(
        "{} {} probe or lifecycle host{ending} {}",
        count("container", &containers),
        if containers.len() == 1 { "uses" } else { "use" },
        quote(hosts)
    );
    problem("probe or lifecycle host", detail)
}

fn privileged(pod: &Pod) -> Option<Problem> {
    let containers = pod.select(|container| container.security["privileged"] == true);
    let containers = setters(false, &containers)?;
    let detail = format!("{containers} must not set securityContext.privileged=true");
    problem("privileged", detail)
}

fn proc_mount(pod: &Pod) -> Option<Problem> {
    let mut values = BTreeSet::new();
    let containers = pod.select(|container| {
        let value = container.security["procMount"].as_str();
        let wrong = value.filter(|value| *value != "Default");
        values.extend(wrong);
        wrong.is_some()
    });
    let containers = setters(false, &containers)?;
    let values = quote(values);
    let detail = format!("{containers} must not set securityContext.procMount to {values}");
    problem("procMount", detail)
}

fn selinux(pod: &Pod, version: u32) -> Option<Problem> {
    let mut types = BTreeSet::new();
    let (mut has_user, mut has_role) = (false, false);
    let mut is_wrong = |security| {
        let get = |key| text(security, &["seLinuxOptions", key]);
        let kind = get("type");
        let is_allowed = ["", "container_t", "container_init_t", "container_kvm_t"].contains(&kind)
            || version >= 31 && kind == "container_engine_t";
        if !is_allowed {
            types.insert(kind);
        }
        let (user, role) = (!get("user").is_empty(), !get("role").is_empty());
        has_user |= user;
        has_role |= role;
        !is_allowed || user || role
    };
    let is_pod = is_wrong(pod.security());
    let containers = pod.select(|container| is_wrong(container.security));
    let setters = setters(is_pod, &containers)?;
    let mut details = Vec::new();
    if !types.is_empty() {
        details.push(count("type", &types.into_iter().collect::<Vec<_>>()));
    }
    if has_user {
        details.push("user may not be set".to_owned());
    }
    if has_role {
        details.push("role may not be set".to_owned());
    }
    let details = details.join("; ");
    let detail = format!("{setters} set forbidden securityContext.seLinuxOptions: {details}");
    problem("seLinuxOptions", detail)
}

/// Before version 1.19, profiles were annotations.
fn seccomp_annotations(pod: &Pod) -> Option<Problem> {
    let prefix = "container.seccomp.security.alpha.kubernetes.io/";
    let mut wrong: Vec<_> = pod
        .annotations()
        .filter(|(key, value)| {
            let container = key.strip_prefix(prefix);
            let is_used = container.is_some_and(|name| {
                let mut containers = pod.containers.iter();
                containers.any(|container| container.name == name)
            });
            let is_allowed = ["runtime/default", "docker/default"].contains(value)
                || value.starts_with("localhost/");
            (is_used || *key == "seccomp.security.alpha.kubernetes.io/pod") && !is_allowed
        })
        .map(|(key, value)| format!("{key}={value:?}"))
        .collect();
    if wrong.is_empty() {
        return None;
    }
    wrong.sort();
    let ending = if wrong.len() == 1 { "" } else { "s" };
    let detail = format!("forbidden annotation{ending} {}", wrong.join(", "));
    problem("seccompProfile", detail)
}

fn seccomp(pod: &Pod, is_required: bool) -> Option<Problem> {
    let (is_pod, containers, types) = wrong_profiles(pod, "seccompProfile");
    if let Some(setters) = setters(is_pod, &containers) {
        let detail = format!(
            "{setters} must not set securityContext.seccompProfile.type to {}",
            quote(types)
        );
        return problem("seccompProfile", detail);
    }
    if !is_required || pod.security()["seccompProfile"].is_object() {
        return None;
    }
    let missing = pod.select(|container| !container.security["seccompProfile"].is_object());
    let missing = setters(false, &missing)?;
    let detail = format!(
        "pod or {missing} must set securityContext.seccompProfile.type to \"RuntimeDefault\" or \
         \"Localhost\""
    );
    problem("seccompProfile", detail)
}

fn sysctls(pod: &Pod, version: u32) -> Option<Problem> {
    let since = |name: &str| match name {
        "kernel.shm_rmid_forced"
        | "net.ipv4.ip_local_port_range"
        | "net.ipv4.tcp_syncookies"
        | "net.ipv4.ping_group_range"
        | "net.ipv4.ip_unprivileged_port_start" => Some(0),
        "net.ipv4.ip_local_reserved_ports" => Some(27),
        "net.ipv4.tcp_keepalive_time"
        | "net.ipv4.tcp_fin_timeout"
        | "net.ipv4.tcp_keepalive_intvl"
        | "net.ipv4.tcp_keepalive_probes" => Some(29),
        "net.ipv4.tcp_rmem" | "net.ipv4.tcp_wmem" => Some(32),
        "net.ipv4.tcp_slow_start_after_idle" | "net.ipv4.tcp_notsent_lowat" => Some(37),
        _ => None,
    };
    let names = items(&pod.security()["sysctls"]).iter();
    let names = names.map(|sysctl| text(sysctl, &["name"]));
    let wrong: Vec<_> = names
        .filter(|name| since(name).is_none_or(|since| version < since))
        .collect();
    if wrong.is_empty() {
        return None;
    }
    problem("forbidden sysctls", wrong.join(", "))
}

fn windows_host_process(pod: &Pod) -> Option<Problem> {
    let is_wrong = |security| at(security, &["windowsOptions", "hostProcess"]) == true;
    let containers = pod.select(|container| is_wrong(container.security));
    let setters = setters(is_wrong(pod.security()), &containers)?;
    let detail = format!("{setters} must not set securityContext.windowsOptions.hostProcess=true");
    problem("hostProcess", detail)
}

fn privilege_escalation(pod: &Pod) -> Option<Problem> {
    let containers =
        pod.select(|container| container.security["allowPrivilegeEscalation"] != false);
    let containers = setters(false, &containers)?;
    let detail = format!("{containers} must set securityContext.allowPrivilegeEscalation=false");
    problem("allowPrivilegeEscalation != false", detail)
}

fn capabilities(pod: &Pod) -> Option<Problem> {
    let missing = pod.select(|container| {
        let dropped = items(at(container.security, &["capabilities", "drop"]));
        !dropped.iter().any(|name| name == "ALL")
    });
    let mut details = Vec::new();
    if !missing.is_empty() {
        let missing = count("container", &missing);
        details.push(format!(
            "{missing} must set securityContext.capabilities.drop=[\"ALL\"]"
        ));
    }
    let (containers, wrong) = wrong_capabilities(pod, &["NET_BIND_SERVICE"]);
    if !containers.is_empty() {
        details.push(describe_capabilities(&containers, wrong));
    }
    if details.is_empty() {
        return None;
    }
    problem("unrestricted capabilities", details.join("; "))
}

fn volumes(pod: &Pod) -> Option<Problem> {
    let allowed = [
        "configMap",
        "csi",
        "downwardAPI",
        "emptyDir",
        "ephemeral",
        "image",
        "persistentVolumeClaim",
        "projected",
        "secret",
    ];
    let mut types = BTreeSet::new();
    let mut names = Vec::new();
    for volume in items(&pod.spec["volumes"]) {
        let sources = volume.as_object().into_iter().flatten();
        let mut sources = sources
            .filter(|(key, source)| *key != "name" && !source.is_null())
            .map(|(key, _)| &**key);
        if sources.clone().any(|source| allowed.contains(&source)) {
            continue;
        }
        names.push(text(volume, &["name"]));
        types.insert(sources.next().unwrap_or("unknown"));
    }
    if names.is_empty() {
        return None;
    }
    let ending = if types.len() == 1 { "" } else { "s" };
    let detail = format!(
        "{} {} restricted volume type{ending} {}",
        count("volume", &names),
        if names.len() == 1 { "uses" } else { "use" },
        quote(types)
    );
    problem("restricted volume types", detail)
}

fn non_root(pod: &Pod) -> Option<Problem> {
    const REASON: &str = "runAsNonRoot != true";
    let own = &pod.security()["runAsNonRoot"];
    let wrong = pod.select(|container| container.security["runAsNonRoot"] == false);
    if let Some(setters) = setters(own == false, &wrong) {
        let detail = format!("{setters} must not set securityContext.runAsNonRoot=false");
        return problem(REASON, detail);
    }
    if own == true {
        return None;
    }
    let missing = pod.select(|container| container.security["runAsNonRoot"].is_null());
    let missing = setters(false, &missing)?;
    let detail = format!("pod or {missing} must set securityContext.runAsNonRoot=true");
    problem(REASON, detail)
}

fn root_user(pod: &Pod) -> Option<Problem> {
    let is_root = |security: &Value| security["runAsUser"] == 0;
    let containers = pod.select(|container| is_root(container.security));
    let setters = setters(is_root(pod.security()), &containers)?;
    problem("runAsUser=0", format!("{setters} must not set runAsUser=0"))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use serde_json::json;

    use super::*;

    fn labels(labels: &Value) -> Value {
        let labels = labels.as_object().expect("labels").iter();
        let labels = labels.map(|(key, value)| (format!("{PREFIX}{key}"), value.clone()));
        json!({"metadata": {"labels": labels.collect::<serde_json::Map<_, _>>()}})
    }

    fn describe(rule: &str, pod: &Value) -> String {
        let (level, version) = rule.split_once(':').expect("rule");
        let rule = Rule {
            level: parse_level(&level.into()).expect("level"),
            version: parse_version(&version.into()).expect("version"),
        };
        let problems = check(rule, pod);
        let problems: Vec<_> = problems.iter().map(Problem::to_string).collect();
        problems.join(", ")
    }

    #[test]
    fn labels_become_a_policy() {
        for (given, enforce, audit, warn, problems) in [
            (
                json!({}),
                "privileged:latest",
                "privileged:latest",
                "privileged:latest",
                0,
            ),
            (
                json!({"enforce": "baseline", "enforce-version": "v1.30"}),
                "baseline:v1.30",
                "privileged:latest",
                "baseline:v1.30",
                0,
            ),
            (
                json!({"enforce": "restricted", "warn": "baseline", "audit-version": "v1.0"}),
                "restricted:latest",
                "privileged:v1.0",
                "baseline:latest",
                0,
            ),
            (
                json!({"enforce": "strict", "audit": "", "warn-version": "v1.01"}),
                "restricted:latest",
                "privileged:latest",
                "privileged:latest",
                3,
            ),
        ] {
            let (policy, causes) = Policy::read(&labels(&given));
            assert_eq!(policy.enforce.to_string(), enforce, "{given}");
            assert_eq!(policy.audit.to_string(), audit, "{given}");
            assert_eq!(policy.warn.to_string(), warn, "{given}");
            assert_eq!(causes.len(), problems, "{given}");
        }
        for version in ["v1.", "v1.-1", "v2.0", "1.30", "v1.+3", "v1.99999999999"] {
            assert_eq!(parse_version(&version.into()), None, "{version}");
        }
    }

    #[test]
    fn messages_are_those_of_upstream() {
        let pod = json!({"spec": {
            "containers": [{"name": "a", "image": "a"}, {"name": "b", "image": "b"}],
        }});
        assert_eq!(describe("baseline:latest", &pod), "");
        assert_eq!(
            describe("restricted:latest", &pod),
            "allowPrivilegeEscalation != false (containers \"a\", \"b\" must set \
             securityContext.allowPrivilegeEscalation=false), unrestricted capabilities \
             (containers \"a\", \"b\" must set securityContext.capabilities.drop=[\"ALL\"]), \
             runAsNonRoot != true (pod or containers \"a\", \"b\" must set \
             securityContext.runAsNonRoot=true), seccompProfile (pod or containers \"a\", \"b\" \
             must set securityContext.seccompProfile.type to \"RuntimeDefault\" or \"Localhost\")"
        );
        let pod = json!({"spec": {
            "hostNetwork": true,
            "securityContext": {
                "seLinuxOptions": {"type": "x", "user": "u"},
                "sysctls": [{"name": "kernel.msgmax"}],
            },
            "containers": [{
                "name": "a",
                "ports": [{"hostPort": 90}, {"hostPort": 8080}],
                "securityContext": {
                    "privileged": true,
                    "capabilities": {"add": ["NET_ADMIN", "KILL"]},
                    "seccompProfile": {"type": "Unconfined"},
                },
            }],
            "volumes": [{"name": "v", "hostPath": {"path": "/"}}],
        }});
        assert_eq!(
            describe("baseline:latest", &pod),
            "non-default capabilities (container \"a\" must not include \"NET_ADMIN\" in \
             securityContext.capabilities.add), host namespaces (hostNetwork=true), hostPath \
             volumes (volume \"v\"), hostPort (container \"a\" uses hostPorts 8080, 90), \
             privileged (container \"a\" must not set securityContext.privileged=true), \
             seLinuxOptions (pod set forbidden securityContext.seLinuxOptions: type \"x\"; user \
             may not be set), seccompProfile (container \"a\" must not set \
             securityContext.seccompProfile.type to \"Unconfined\"), forbidden sysctls \
             (kernel.msgmax)"
        );
    }

    #[test]
    fn checks_depend_on_the_version() {
        let probe = json!({"spec": {"containers": [
            {"name": "a", "livenessProbe": {"httpGet": {"host": "example.org"}}},
        ]}});
        assert_eq!(describe("baseline:v1.33", &probe), "");
        assert_eq!(
            describe("baseline:v1.34", &probe),
            "probe or lifecycle host (container \"a\" uses probe or lifecycle host \"example.org\")"
        );
        assert_eq!(
            describe("baseline:v1.999", &probe),
            describe("baseline:latest", &probe)
        );
        let users = json!({"spec": {"hostUsers": false, "containers": [
            {"name": "a", "securityContext": {"procMount": "Unmasked"}},
        ]}});
        assert_eq!(describe("baseline:v1.35", &users), "");
        let message = "procMount (container \"a\" must not set securityContext.procMount to \
                       \"Unmasked\")";
        assert_eq!(describe("baseline:v1.34", &users), message);
        assert!(describe("restricted:v1.35", &users).contains(message));
    }

    /// Needs the directory `test/testdata` of the module `k8s.io/pod-security-admission`.
    #[test]
    #[ignore = "needs files of upstream"]
    fn fixtures_of_upstream_have_the_same_result() {
        let root = std::env::var("POD_SECURITY_FIXTURES").expect("directory");
        let entries = |path: &Path| {
            let entries = fs::read_dir(path)
                .expect("read")
                .map(|entry| entry.expect("entry"));
            entries.map(|entry| entry.path()).collect::<Vec<_>>()
        };
        let mut count = 0;
        for level in ["baseline", "restricted"] {
            for version in entries(&Path::new(&root).join(level)) {
                let version_name = version.file_name().expect("name").to_string_lossy();
                let rule = format!("{level}:{version_name}");
                for (directory, is_allowed) in [("pass", true), ("fail", false)] {
                    for path in entries(&version.join(directory)) {
                        let pod = fs::read_to_string(&path).expect("read");
                        let mut pod = crate::yaml::parse(&pod).expect("parse");
                        let volumes = pod["spec"]["volumes"].as_array_mut();
                        for volume in volumes.into_iter().flatten() {
                            // The API does this with new Pods.
                            if volume.as_object().is_some_and(|fields| fields.len() == 1) {
                                volume["emptyDir"] = json!({});
                            }
                        }
                        let problems = describe(&rule, &pod);
                        assert_eq!(problems.is_empty(), is_allowed, "{path:?}: {problems}");
                        count += 1;
                    }
                }
            }
        }
        assert!(count > 1000, "{count}");
    }
}
