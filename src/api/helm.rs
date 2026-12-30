//! Charts that the server installs with Helm (`helm.kubelik.dev`).

use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, ObjectMeta};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::document::{at, set_default, text};
use super::error::Cause;
use super::validation::is_dns_label;

pub(super) const GROUP: &str = "helm.kubelik.dev";
/// Helm itself has this limit for the names of releases.
const MAX_NAME: usize = 53;
/// In seconds. A step that hangs also blocks other HelmCharts.
const MAX_TIMEOUT: i64 = 3600;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct HelmChart {
    #[serde(default)]
    api_version: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    metadata: ObjectMeta,
    #[serde(default)]
    spec: Spec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    status: Option<Status>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Spec {
    /// The name of a chart in the repository, or the URL of a chart.
    chart: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_namespace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    create_namespace: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    values: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_seconds: Option<i64>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Status {
    #[serde(skip_serializing_if = "Option::is_none")]
    observed_generation: Option<i64>,
    /// The number that Helm gave to the present state of the release.
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chart_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_version: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    conditions: Vec<Condition>,
}

pub(super) fn prepare(chart: &mut Value) {
    if let Some(chart) = chart.as_object_mut() {
        chart.remove("status");
    }
}

pub(super) fn set_defaults(chart: &mut Value) {
    let namespace = text(chart, &["metadata", "namespace"]).to_owned();
    let Some(spec) = chart.get_mut("spec").filter(|spec| spec.is_object()) else {
        return;
    };
    if !namespace.is_empty() {
        set_default(spec, "targetNamespace", namespace);
    }
    set_default(spec, "timeoutSeconds", 300);
}

fn is_url(text: &str, schemes: &[&str]) -> bool {
    let is_plain = |character: char| character.is_ascii_graphic();
    let rest = schemes.iter().find_map(|scheme| text.strip_prefix(scheme));
    rest.is_some_and(|rest| {
        // Everybody who can read the object or the list of processes could read a password.
        let host = rest.split('/').next().unwrap_or_default();
        !host.is_empty() && !host.contains('@') && rest.chars().all(is_plain)
    })
}

/// The server passes these texts to Helm, which would also accept options and files of the server.
pub(super) fn validate(chart: &Value, causes: &mut Vec<Cause>) {
    let spec = at(chart, &["spec"]);
    let mut check = |field: &str, is_valid: bool, detail: &str| {
        if !is_valid {
            let value = &spec[field];
            causes.push(Cause::invalid(format!("spec.{field}"), value, detail));
        }
    };
    let (name, repository) = (text(spec, &["chart"]), &spec["repository"]);
    if repository.is_null() {
        check(
            "chart",
            is_url(name, &["https://", "http://", "oci://"]),
            "must be a URL that starts with https://, http://, or oci://, unless there is a \
             repository",
        );
    } else {
        let is_simple = name.starts_with(|first: char| first.is_ascii_alphanumeric())
            && name
                .chars()
                .all(|other| other.is_ascii_alphanumeric() || "-_.".contains(other));
        check("chart", is_simple, "must be the name of a chart");
        check(
            "repository",
            is_url(text(spec, &["repository"]), &["https://", "http://"]),
            "must start with https:// or http://",
        );
    }
    if let Some(version) = spec["version"].as_str() {
        let is_simple = !version.starts_with('-')
            && version
                .chars()
                .all(|other| other == ' ' || other.is_ascii_graphic());
        check("version", is_simple && !version.is_empty(), "is no version");
    }
    if let Some(namespace) = spec["targetNamespace"].as_str() {
        let detail = "must be the name of a namespace";
        check("targetNamespace", is_dns_label(namespace), detail);
    }
    let seconds = spec["timeoutSeconds"].as_i64().unwrap_or(1);
    let detail = format!("must be between 1 and {MAX_TIMEOUT}");
    check(
        "timeoutSeconds",
        (1..=MAX_TIMEOUT).contains(&seconds),
        &detail,
    );
    if text(chart, &["metadata", "name"]).len() > MAX_NAME {
        let detail = format!("must have at most {MAX_NAME} characters");
        let name = &chart["metadata"]["name"];
        causes.push(Cause::invalid("metadata.name", name, &detail));
    }
}

pub(super) fn validate_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let [new, old] = [new, old].map(|chart| at(chart, &["spec", "targetNamespace"]));
    if new != old {
        let detail = "cannot change, because Helm cannot move releases";
        causes.push(Cause::invalid("spec.targetNamespace", new, detail));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn helm_gets_no_options_or_files() {
        let is_valid = |spec: Value| {
            let chart = json!({"metadata": {"name": "web", "namespace": "default"}, "spec": spec});
            let mut causes = Vec::new();
            validate(&chart, &mut causes);
            causes.is_empty()
        };
        let repository = "https://charts.example.com";
        for spec in [
            json!({"chart": "web", "repository": repository, "version": ">= 1.2"}),
            json!({"chart": "oci://ghcr.io/example/web", "version": "1.2.3"}),
            json!({"chart": "https://example.com/web.tgz", "targetNamespace": "web"}),
            json!({"chart": "oci://a/b@sha256:0", "timeoutSeconds": 3600}),
        ] {
            assert!(is_valid(spec.clone()), "{spec}");
        }
        for spec in [
            json!({}),
            json!({"chart": "web"}),
            json!({"chart": "/etc/chart"}),
            json!({"chart": "./chart"}),
            json!({"chart": "--post-renderer=/bin/sh"}),
            json!({"chart": "file:///etc/chart"}),
            json!({"chart": "--debug", "repository": repository}),
            json!({"chart": "../chart", "repository": repository}),
            json!({"chart": "a/b", "repository": repository}),
            json!({"chart": "web", "repository": "/etc"}),
            json!({"chart": "web", "repository": repository, "version": "--devel"}),
            json!({"chart": "oci://a/b", "targetNamespace": "--a"}),
            json!({"chart": "oci://a/b", "timeoutSeconds": 0}),
            json!({"chart": "oci://a/b", "timeoutSeconds": 3601}),
            json!({"chart": "oci://user:password@a/b"}),
            json!({"chart": "web", "repository": "https://user:password@example.com"}),
        ] {
            assert!(!is_valid(spec.clone()), "{spec}");
        }
    }
}
