//! Servers in Pods that add their own groups to the API (`apiregistration.k8s.io`).

use serde_json::{Value, json};

use super::custom::{Types, intern};
use super::document::{at, is_deleting, items, name, now_timestamp, set_default, text};
use super::error::Cause;
use super::resource::{Resource, USAGE_GROUP};
use super::validation::{is_dns_label, is_dns_subdomain};

pub(crate) const GROUP: &str = "apiregistration.k8s.io";
/// Marks the entries that the server writes for its own groups.
pub(crate) const MANAGED_LABEL: &str = "kube-aggregator.kubernetes.io/automanaged";
/// Custom types come after all others, so that their names never hide those of the server.
const CUSTOM_PRIORITY: (i64, i64) = (1000, 100);

pub(super) fn prepare(service: &mut Value) {
    service["status"] = if is_local(service) {
        json!({"conditions": [local_condition()]})
    } else {
        json!({})
    };
}

pub(crate) fn is_local(service: &Value) -> bool {
    at(service, &["spec", "service"]).is_null()
}

/// The condition of groups that this server has itself.
pub(crate) fn local_condition() -> Value {
    json!({
        "type": "Available",
        "status": "True",
        "lastTransitionTime": now_timestamp(),
        "reason": "Local",
        "message": "Local APIServices are always available",
    })
}

pub(super) fn set_defaults(service: &mut Value) {
    if !is_local(service) && service["spec"]["service"].is_object() {
        set_default(&mut service["spec"]["service"], "port", 443);
    }
}

pub(super) fn validate(service: &Value, causes: &mut Vec<Cause>) {
    let spec = &service["spec"];
    let (group, version) = (text(spec, &["group"]), text(spec, &["version"]));
    if name(service) != format!("{version}.{group}") {
        let detail = "must be `spec.version+\".\"+spec.group`";
        let name = &service["metadata"]["name"];
        causes.push(Cause::invalid("metadata.name", name, detail));
    }
    if group.is_empty() && version != "v1" {
        causes.push(Cause::required(
            "spec.group",
            "only v1 may have an empty group",
        ));
    } else if !group.is_empty() && !is_dns_subdomain(group) {
        let detail = "must be a DNS subdomain";
        causes.push(Cause::invalid("spec.group", &spec["group"], detail));
    }
    if !is_dns_label(version) || !version.starts_with(|first: char| first.is_ascii_lowercase()) {
        let detail = "must be a DNS label that starts with a letter";
        causes.push(Cause::invalid("spec.version", &spec["version"], detail));
    }
    for (key, limit) in [("groupPriorityMinimum", 20000), ("versionPriority", 1000)] {
        let value = spec[key].as_i64().unwrap_or_default();
        if !(1..=limit).contains(&value) {
            let detail = format!("must be positive and not more than {limit}");
            causes.push(Cause::invalid(
                format!("spec.{key}"),
                &value.into(),
                &detail,
            ));
        }
    }
    let has_bundle = !text(spec, &["caBundle"]).is_empty();
    let is_insecure = spec["insecureSkipTLSVerify"] == true;
    if is_local(service) {
        for (key, is_set) in [
            ("caBundle", has_bundle),
            ("insecureSkipTLSVerify", is_insecure),
        ] {
            if is_set {
                let detail = "only possible together with a service";
                causes.push(Cause::invalid(format!("spec.{key}"), &spec[key], detail));
            }
        }
    } else {
        let target = &spec["service"];
        for key in ["namespace", "name"] {
            if text(target, &[key]).is_empty() {
                causes.push(Cause::required(format!("spec.service.{key}"), ""));
            }
        }
        if !(1..=65535).contains(&target["port"].as_i64().unwrap_or_default()) {
            let detail = "must be between 1 and 65535";
            causes.push(Cause::invalid("spec.service.port", &target["port"], detail));
        }
        if has_bundle && is_insecure {
            let detail = "may not be true if caBundle is present";
            let value = &true.into();
            causes.push(Cause::invalid("spec.insecureSkipTLSVerify", value, detail));
        }
    }
    for (index, condition) in items(at(service, &["status", "conditions"]))
        .iter()
        .enumerate()
    {
        if !["True", "False", "Unknown"].contains(&text(condition, &["status"])) {
            let detail = "supported values: \"True\", \"False\", \"Unknown\"";
            let field = format!("status.conditions[{index}].status");
            causes.push(Cause::invalid(field, &condition["status"], detail));
        }
    }
}

/// One version of a group that a server in a Pod answers for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Remote {
    /// The name of the entry.
    pub name: String,
    pub group: &'static str,
    pub version: &'static str,
    pub namespace: String,
    pub service: String,
    pub port: u16,
    /// In Base64. Empty for the authorities that the system trusts.
    pub bundle: String,
    pub is_insecure: bool,
    priority: (i64, i64),
}

impl Remote {
    /// `None` if this server answers itself. Nobody can take over its own groups, except the usage
    /// of nodes and Pods, for which there are other servers.
    fn read(entry: &Value) -> Option<Self> {
        let spec = &entry["spec"];
        let group = text(spec, &["group"]);
        let is_own = group.is_empty() || Resource::groups().contains(&group);
        if is_local(entry) || is_deleting(entry) || is_own && group != USAGE_GROUP {
            return None;
        }
        let target = &spec["service"];
        Some(Self {
            name: name(entry).to_owned(),
            // The number of groups is small, and they rarely change.
            group: intern(group),
            version: intern(text(spec, &["version"])),
            namespace: text(target, &["namespace"]).to_owned(),
            service: text(target, &["name"]).to_owned(),
            port: u16::try_from(target["port"].as_u64()?).ok()?,
            bundle: text(spec, &["caBundle"]).to_owned(),
            is_insecure: spec["insecureSkipTLSVerify"] == true,
            priority: (
                spec["groupPriorityMinimum"].as_i64()?,
                spec["versionPriority"].as_i64()?,
            ),
        })
    }

    pub(crate) fn all(entries: &[Value]) -> Vec<Self> {
        entries.iter().filter_map(Self::read).collect()
    }

    /// The path of the version in the API.
    pub(crate) fn path(&self) -> String {
        format!("/apis/{}/{}", self.group, self.version)
    }

    pub(super) fn priority(&self) -> (i64, i64) {
        self.priority
    }
}

/// The priority of a group of this server and of its version, as upstream. Clients use the first
/// group that has a type with the name that the user gives.
pub(super) fn priority(group: &str) -> (i64, i64) {
    let group = match group {
        // Upstream always puts this group first.
        GROUP => 20000,
        "" => 18000,
        "apps" => 17800,
        "events.k8s.io" => 17750,
        "authentication.k8s.io" => 17700,
        "authorization.k8s.io" => 17600,
        "autoscaling" => 17500,
        "batch" => 17400,
        super::certificates::GROUP => 17300,
        "networking.k8s.io" => 17200,
        "policy" => 17100,
        "rbac.authorization.k8s.io" => 17000,
        "storage.k8s.io" => 16800,
        "apiextensions.k8s.io" | "admissionregistration.k8s.io" => 16700,
        "scheduling.k8s.io" => 16600,
        "coordination.k8s.io" => 16500,
        "node.k8s.io" => 16300,
        "discovery.k8s.io" => 16200,
        "flowcontrol.apiserver.k8s.io" => 16100,
        super::devices::GROUP => 15900,
        super::migration::GROUP => 15800,
        USAGE_GROUP => 100,
        _ => return CUSTOM_PRIORITY,
    };
    (group, 15)
}

/// The entries for everything that this server answers itself, and whether each belongs to a group
/// that is always there.
pub(crate) fn local_entries(types: &Types) -> Vec<(Value, bool)> {
    let own = Resource::groups();
    let entry = |group: &str, version: &str| {
        let is_own = group.is_empty() || own.contains(&group);
        let (group_priority, version_priority) = priority(group);
        let entry = json!({
            "metadata": {
                "name": format!("{version}.{group}"),
                "labels": {MANAGED_LABEL: if is_own { "onstart" } else { "true" }},
            },
            "spec": {
                "group": group,
                "version": version,
                "groupPriorityMinimum": group_priority,
                "versionPriority": version_priority,
            },
        });
        (entry, is_own)
    };
    let groups = types.groups().into_iter();
    // Another server for the usage could not be installed with Helm if there were an entry.
    let groups = groups.filter(|group| ![GROUP, USAGE_GROUP].contains(group));
    let versions = groups.flat_map(|group| {
        let versions = types.local_versions(group).into_iter();
        versions.map(move |version| (group, version))
    });
    std::iter::once(("", "v1"))
        .chain(versions)
        .map(|(group, version)| entry(group, version))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn important_groups_come_first() {
        let entry = |version: &str, group: &str, priorities: [i64; 2]| {
            json!({
                "metadata": {"name": format!("{version}.{group}")},
                "spec": {
                    "group": group,
                    "version": version,
                    "groupPriorityMinimum": priorities[0],
                    "versionPriority": priorities[1],
                    "service": {"namespace": "a", "name": "b", "port": 443},
                },
            })
        };
        let types = Types::with_remotes(&[
            entry("v1", "a.example.org", [500, 10]),
            entry("v2", "a.example.org", [2000, 10]),
            entry("v1beta1", "a.example.org", [500, 20]),
            entry("v2", "metrics.k8s.io", [100, 200]),
        ]);
        let groups = types.groups();
        assert_eq!(&groups[..3], [GROUP, "apps", "events.k8s.io"]);
        let position = |name: &str| groups.iter().position(|group| *group == name);
        assert!(position("a.example.org") < position("helm.kubelik.dev"));
        assert_eq!(groups.last(), Some(&USAGE_GROUP));
        assert_eq!(types.versions("a.example.org"), ["v1beta1", "v2", "v1"]);
        assert_eq!(types.versions(USAGE_GROUP), ["v2", "v1beta1"]);
        let entries = local_entries(&types);
        let names: Vec<_> = entries.iter().map(|(entry, _)| name(entry)).collect();
        assert_eq!(&names[..3], ["v1.", "v1.apps", "v1.events.k8s.io"]);
        assert!(!names.iter().any(|name| name.contains("example.org")));
    }

    #[test]
    fn entries_have_to_be_consistent() {
        let check = |change: Value| {
            let mut entry = json!({
                "metadata": {"name": "v1.example.org"},
                "spec": {
                    "group": "example.org",
                    "version": "v1",
                    "groupPriorityMinimum": 100,
                    "versionPriority": 100,
                    "service": {"namespace": "a", "name": "b"},
                },
            });
            for (key, value) in change.as_object().into_iter().flatten() {
                entry["spec"][key] = value.clone();
            }
            set_defaults(&mut entry);
            let mut causes = Vec::new();
            validate(&entry, &mut causes);
            let fields = causes.into_iter().map(|cause| cause.field);
            fields.collect::<Vec<_>>()
        };
        assert!(check(json!({})).is_empty());
        for (change, expected) in [
            (json!({"version": "v2"}), &["metadata.name"][..]),
            (json!({"group": ""}), &["metadata.name"]),
            (
                json!({"groupPriorityMinimum": 20001}),
                &["spec.groupPriorityMinimum"],
            ),
            (json!({"versionPriority": 0}), &["spec.versionPriority"]),
            (
                json!({"service": {"name": "b"}}),
                &["spec.service.namespace"],
            ),
            (
                json!({"service": {"namespace": "a", "name": "b", "port": 70000}}),
                &["spec.service.port"],
            ),
            (
                json!({"caBundle": "YQ==", "insecureSkipTLSVerify": true}),
                &["spec.insecureSkipTLSVerify"],
            ),
            (
                json!({"service": null, "caBundle": "YQ=="}),
                &["spec.caBundle"],
            ),
        ] {
            assert_eq!(check(change.clone()), expected, "{change}");
        }
    }
}
