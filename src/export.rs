//! `kbk export`: the objects that people created, without what the cluster added, so that
//! `kubectl apply` can create them in another cluster.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use crate::api::document::{items, text};
use crate::client::{self, ClientError};
use crate::config::EffectiveConfig;

/// Namespaces that every cluster has.
const NAMESPACES: [&str; 4] = ["default", "kube-system", "kube-public", "kube-node-lease"];

/// Types whose objects the cluster makes and removes by itself, or that describe this machine.
const SKIPPED: [(&str, &str); 13] = [
    ("", "events"),
    ("", "nodes"),
    ("", "componentstatuses"),
    ("apps", "controllerrevisions"),
    ("events.k8s.io", "events"),
    ("coordination.k8s.io", "leases"),
    ("certificates.k8s.io", "certificatesigningrequests"),
    // The kubelet asks for certificates of the Pods that run.
    ("certificates.k8s.io", "podcertificaterequests"),
    ("storage.k8s.io", "csinodes"),
    ("storage.k8s.io", "volumeattachments"),
    ("storage.k8s.io", "csistoragecapacities"),
    ("resource.k8s.io", "resourceslices"),
    // A migration is done once, in the cluster that it was meant for.
    ("storagemigration.k8s.io", "storageversionmigrations"),
];

/// Annotations that the cluster or kubectl write.
const ADDED_ANNOTATIONS: [&str; 7] = [
    "kubectl.kubernetes.io/last-applied-configuration",
    "deployment.kubernetes.io/",
    "pv.kubernetes.io/",
    "volume.kubernetes.io/",
    "volume.beta.kubernetes.io/",
    "kubelik.dev/",
    "apf.kubernetes.io/",
];

/// Labels that a Job gives its Pods, so that its selector finds them.
const JOB_LABELS: [&str; 4] = [
    "controller-uid",
    "batch.kubernetes.io/controller-uid",
    "job-name",
    "batch.kubernetes.io/job-name",
];

/// Types whose objects run containers. They come after what they use, such as ServiceAccounts.
const WORKLOADS: [(&str, &str); 8] = [
    ("", "pods"),
    ("", "replicationcontrollers"),
    ("apps", "deployments"),
    ("apps", "statefulsets"),
    ("apps", "daemonsets"),
    ("apps", "replicasets"),
    ("batch", "jobs"),
    ("batch", "cronjobs"),
];

/// Types that check or change other objects. They come last, because they can refuse everything
/// else until the servers behind them run.
const ADMISSION: [(&str, &str); 7] = [
    (
        "admissionregistration.k8s.io",
        "mutatingwebhookconfigurations",
    ),
    (
        "admissionregistration.k8s.io",
        "validatingwebhookconfigurations",
    ),
    (
        "admissionregistration.k8s.io",
        "validatingadmissionpolicies",
    ),
    (
        "admissionregistration.k8s.io",
        "validatingadmissionpolicybindings",
    ),
    ("admissionregistration.k8s.io", "mutatingadmissionpolicies"),
    (
        "admissionregistration.k8s.io",
        "mutatingadmissionpolicybindings",
    ),
    ("apiregistration.k8s.io", "apiservices"),
];

/// The managers of EndpointSlices that the cluster writes.
const SLICE_MANAGERS: [&str; 2] = [
    "endpointslice-controller.k8s.io",
    "endpointslicemirroring-controller.k8s.io",
];

/// Fields of a token Secret that the cluster fills in. A uid of the old cluster would make the new
/// one delete the Secret.
const TOKEN_DATA: [&str; 3] = ["token", "ca.crt", "namespace"];
const TOKEN_ACCOUNT_UID: &str = "kubernetes.io/service-account.uid";

/// What an export contains.
pub struct Export {
    /// The objects, in an order that `kubectl apply` can create them in.
    pub objects: Vec<Value>,
    /// Secrets that were left out, as namespace/name.
    pub secrets: Vec<String>,
}

/// A type of object: its group and version, its plural name, and its kind.
struct Resource {
    group_version: String,
    group: String,
    name: String,
    kind: String,
}

/// Export the objects of the server with this configuration. Secrets only if asked.
pub fn export(config: &EffectiveConfig, with_secrets: bool) -> Result<Export, ClientError> {
    let mut objects = Vec::new();
    for resource in resources(config)? {
        let path = match resource.group.as_str() {
            "" => format!("/api/v1/{}", resource.name),
            _ => format!("/apis/{}/{}", resource.group_version, resource.name),
        };
        let list = client::get(config, &path)?;
        for item in items(&list["items"]) {
            let mut object = item.clone();
            object["apiVersion"] = resource.group_version.clone().into();
            object["kind"] = resource.kind.clone().into();
            objects.push((resource.group.clone(), resource.name.clone(), object));
        }
    }
    Ok(select(objects, with_secrets))
}

/// The types that can be listed and created, in the preferred version of each group. Groups of
/// other API servers are left out, because their objects are not in this cluster.
fn resources(config: &EffectiveConfig) -> Result<Vec<Resource>, ClientError> {
    let services = client::get(config, "/apis/apiregistration.k8s.io/v1/apiservices")?;
    let remote: BTreeSet<String> = items(&services["items"])
        .iter()
        .filter(|service| !service["spec"]["service"].is_null())
        .map(|service| {
            let spec = &service["spec"];
            format!("{}/{}", text(spec, &["group"]), text(spec, &["version"]))
        })
        .collect();
    let mut versions = vec![(String::new(), "v1".to_owned())];
    let groups = client::get(config, "/apis")?;
    for group in items(&groups["groups"]) {
        let version = text(group, &["preferredVersion", "groupVersion"]);
        if !remote.contains(version) {
            versions.push((text(group, &["name"]).to_owned(), version.to_owned()));
        }
    }
    let mut resources = Vec::new();
    for (group, group_version) in versions {
        let path = match group.as_str() {
            "" => "/api/v1".to_owned(),
            _ => format!("/apis/{group_version}"),
        };
        let list = client::get(config, &path)?;
        for resource in items(&list["resources"]) {
            let name = text(resource, &["name"]);
            let verbs = items(&resource["verbs"]);
            let can = |verb: &str| verbs.iter().any(|item| item == verb);
            let is_skipped = SKIPPED.contains(&(group.as_str(), name));
            if name.contains('/') || !can("list") || !can("create") || is_skipped {
                continue;
            }
            resources.push(Resource {
                group_version: group_version.clone(),
                group: group.clone(),
                name: name.to_owned(),
                kind: text(resource, &["kind"]).to_owned(),
            });
        }
    }
    Ok(resources)
}

/// Keep the objects that people made, clean them, and sort them.
fn select(objects: Vec<(String, String, Value)>, with_secrets: bool) -> Export {
    // Volumes that a provisioner made for a claim come back with the claim.
    let provisioned: BTreeSet<String> = objects
        .iter()
        .filter(|(group, name, _)| group.is_empty() && name == "persistentvolumes")
        .filter(|(_, _, volume)| is_provisioned(volume))
        .map(|(_, _, volume)| text(volume, &["metadata", "name"]).to_owned())
        .collect();
    // A HelmChart installs its release again, so the objects of the release are not needed.
    let releases: BTreeSet<(String, String)> = objects
        .iter()
        .filter(|(group, name, _)| group == "helm.kubelik.dev" && name == "helmcharts")
        .map(|(_, _, chart)| {
            let target = match text(chart, &["spec", "targetNamespace"]) {
                "" => text(chart, &["metadata", "namespace"]),
                target => target,
            };
            let name = text(chart, &["metadata", "name"]);
            (target.to_owned(), name.to_owned())
        })
        .collect();
    // The cluster writes the Endpoints of Services with a selector.
    let selected: BTreeSet<(String, String)> = objects
        .iter()
        .filter(|(group, name, _)| group.is_empty() && name == "services")
        .filter(|(_, _, service)| !service["spec"]["selector"].is_null())
        .map(|(_, _, service)| {
            let metadata = &service["metadata"];
            let namespace = text(metadata, &["namespace"]).to_owned();
            (namespace, text(metadata, &["name"]).to_owned())
        })
        .collect();
    let context = Context { releases, selected };
    let custom: BTreeSet<String> = objects
        .iter()
        .filter(|(_, name, _)| name == "customresourcedefinitions")
        .map(|(_, _, definition)| text(definition, &["spec", "group"]).to_owned())
        .collect();

    let mut secrets = Vec::new();
    let mut kept = Vec::new();
    for (group, name, mut object) in objects {
        if !is_made_by_people(&group, &name, &object, &context) {
            continue;
        }
        if group.is_empty() && name == "secrets" && !with_secrets {
            let metadata = &object["metadata"];
            let namespace = text(metadata, &["namespace"]);
            secrets.push(format!("{namespace}/{}", text(metadata, &["name"])));
            continue;
        }
        clean(&group, &name, &mut object, &provisioned);
        let kind = (group.as_str(), name.as_str());
        let rank = match kind {
            ("", "namespaces") => 0,
            (_, "customresourcedefinitions") => 1,
            _ if ADMISSION.contains(&kind) => 6,
            _ if custom.contains(&group) => 5,
            _ if WORKLOADS.contains(&kind) => 4,
            _ if object["metadata"]["namespace"].is_null() => 2,
            _ => 3,
        };
        kept.push((rank, group, name, object));
    }
    kept.sort_by(|a, b| {
        let key = |(rank, group, name, object): &(u8, String, String, Value)| {
            let metadata = &object["metadata"];
            let namespace = text(metadata, &["namespace"]).to_owned();
            let object_name = text(metadata, &["name"]).to_owned();
            (*rank, group.clone(), name.clone(), namespace, object_name)
        };
        key(a).cmp(&key(b))
    });
    secrets.sort();
    Export {
        objects: kept.into_iter().map(|(.., object)| object).collect(),
        secrets,
    }
}

fn is_provisioned(volume: &Value) -> bool {
    let annotations = &volume["metadata"]["annotations"];
    !annotations["pv.kubernetes.io/provisioned-by"].is_null()
}

/// What the choice of objects depends on, beyond the object itself.
struct Context {
    /// Helm releases that HelmCharts install, as namespace and name.
    releases: BTreeSet<(String, String)>,
    /// Services with a selector, as namespace and name.
    selected: BTreeSet<(String, String)>,
}

/// Whether people made the object, rather than a controller, an add-on, or the cluster itself.
fn is_made_by_people(group: &str, resource: &str, object: &Value, context: &Context) -> bool {
    let metadata = &object["metadata"];
    let name = text(metadata, &["name"]);
    let namespace = text(metadata, &["namespace"]);
    let labels = &metadata["labels"];
    let annotations = &metadata["annotations"];
    let release = (
        text(annotations, &["meta.helm.sh/release-namespace"]).to_owned(),
        text(annotations, &["meta.helm.sh/release-name"]).to_owned(),
    );
    // A controller makes again what it controls. Other owners only remove what they own.
    let is_controlled = items(&metadata["ownerReferences"])
        .iter()
        .any(|owner| owner["controller"] == true);
    // Helm keeps the history of a release in Secrets, which a new installation starts again.
    let is_release_history = text(object, &["type"]) == "helm.sh/release.v1"
        && labels["owner"] == "helm"
        && context
            .releases
            .contains(&(namespace.to_owned(), text(labels, &["name"]).to_owned()));
    let is_system = is_controlled
        || !labels["kubelik.dev/addon"].is_null()
        || labels["kubernetes.io/bootstrapping"] == "rbac-defaults"
        || annotations["apf.kubernetes.io/autoupdate-spec"] == "true"
        || context.releases.contains(&release)
        || is_release_history;
    if is_system {
        return false;
    }
    match (group, resource) {
        ("", "namespaces") => !NAMESPACES.contains(&name),
        // Every namespace has one, but people can add pull secrets to it.
        ("", "serviceaccounts") => {
            name != "default"
                || !object["imagePullSecrets"].is_null()
                || !object["automountServiceAccountToken"].is_null()
        }
        ("", "configmaps") => {
            name != "kube-root-ca.crt" && !name.starts_with("extension-apiserver-authentication")
        }
        ("", "services") => !(namespace == "default" && name == "kubernetes"),
        ("", "endpoints") => {
            let service = (namespace.to_owned(), name.to_owned());
            let is_api = namespace == "default" && name == "kubernetes";
            !is_api && !context.selected.contains(&service)
        }
        ("discovery.k8s.io", "endpointslices") => {
            let manager = text(labels, &["endpointslice.kubernetes.io/managed-by"]);
            let is_api = namespace == "default" && name == "kubernetes";
            !is_api && !SLICE_MANAGERS.contains(&manager)
        }
        ("", "secrets") => text(object, &["type"]) != "bootstrap.kubernetes.io/token",
        ("", "persistentvolumes") => !is_provisioned(object),
        ("rbac.authorization.k8s.io", _) => !name.starts_with("system:"),
        ("scheduling.k8s.io", "priorityclasses") => !name.starts_with("system-"),
        ("apiregistration.k8s.io", "apiservices") => !object["spec"]["service"].is_null(),
        // Every cluster has these, and recreates them if they are missing.
        ("flowcontrol.apiserver.k8s.io", _) => !matches!(name, "exempt" | "catch-all"),
        ("networking.k8s.io", "servicecidrs") => name != "kubernetes",
        _ => true,
    }
}

/// Remove what the cluster added: the status, the identity of the object, and fields that it fills
/// in, such as addresses.
fn clean(group: &str, resource: &str, object: &mut Value, provisioned: &BTreeSet<String>) {
    let Some(map) = object.as_object_mut() else {
        return;
    };
    map.remove("status");
    let old = map.remove("metadata").unwrap_or_default();
    let mut metadata = Map::new();
    for key in ["name", "namespace", "labels", "annotations"] {
        if let Some(value) = old.get(key) {
            metadata.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(Value::Object(annotations)) = metadata.get_mut("annotations") {
        annotations.retain(|key, _| {
            !ADDED_ANNOTATIONS
                .iter()
                .any(|added| key == added || added.ends_with('/') && key.starts_with(added))
        });
    }
    // The new cluster writes another token into the Secret.
    if resource == "secrets"
        && map
            .get("type")
            .is_some_and(|kind| kind == "kubernetes.io/service-account-token")
    {
        if let Some(Value::Object(annotations)) = metadata.get_mut("annotations") {
            annotations.remove(TOKEN_ACCOUNT_UID);
        }
        if let Some(data) = map.get_mut("data") {
            remove(data, &TOKEN_DATA);
        }
    }
    metadata.retain(|_, value| !matches!(value, Value::Object(map) if map.is_empty()));
    map.retain(|key, value| {
        key != "data" || !matches!(value, Value::Object(data) if data.is_empty())
    });

    let spec = map.get_mut("spec");
    match (group, resource, spec) {
        ("", "namespaces", _) => {
            map.remove("spec");
        }
        ("", "services", Some(spec)) => {
            if spec["clusterIP"] != "None" {
                remove(spec, &["clusterIP", "clusterIPs"]);
            }
            remove(spec, &["healthCheckNodePort"]);
        }
        ("", "persistentvolumeclaims", Some(spec)) => {
            if provisioned.contains(text(spec, &["volumeName"])) {
                remove(spec, &["volumeName"]);
            }
        }
        ("", "persistentvolumes", Some(spec)) => remove(spec, &["claimRef"]),
        ("", "pods", Some(spec)) => clean_pod(spec),
        ("batch", "jobs", Some(spec)) if spec["manualSelector"] != true => {
            remove(spec, &["selector"]);
            if let Some(Value::Object(labels)) = spec.pointer_mut("/template/metadata/labels") {
                labels.retain(|key, _| !JOB_LABELS.contains(&key.as_str()));
            }
        }
        _ => {}
    }

    // The usual order of the fields, which makes the file easier to read.
    let mut ordered = Map::new();
    for key in ["apiVersion", "kind"] {
        if let Some(value) = map.remove(key) {
            ordered.insert(key.to_owned(), value);
        }
    }
    ordered.insert("metadata".to_owned(), metadata.into());
    ordered.append(map);
    *object = ordered.into();
}

/// A Pod without an owner: remove its node and the token that the cluster mounted into it.
fn clean_pod(spec: &mut Value) {
    remove(spec, &["nodeName", "serviceAccount"]);
    let is_token = |volume: &Value| text(volume, &["name"]).starts_with("kube-api-access-");
    let tokens: Vec<String> = items(&spec["volumes"])
        .iter()
        .filter(|volume| is_token(volume))
        .map(|volume| text(volume, &["name"]).to_owned())
        .collect();
    if let Some(Value::Array(volumes)) = spec.get_mut("volumes") {
        volumes.retain(|volume| !is_token(volume));
    }
    for kind in ["initContainers", "containers", "ephemeralContainers"] {
        let Some(Value::Array(containers)) = spec.get_mut(kind) else {
            continue;
        };
        for container in containers {
            if let Some(Value::Array(mounts)) = container.get_mut("volumeMounts") {
                mounts.retain(|mount| !tokens.iter().any(|name| mount["name"] == *name));
            }
        }
    }
}

fn remove(value: &mut Value, keys: &[&str]) {
    if let Some(map) = value.as_object_mut() {
        for key in keys {
            map.remove(*key);
        }
    }
}

/// The export as a stream of YAML documents, with a note at the start.
pub fn to_yaml(export: &Export, note: &str) -> String {
    let mut out = String::new();
    for line in note.lines() {
        out.push_str(&format!("# {line}\n"));
    }
    for object in &export.objects {
        out.push_str("---\n");
        out.push_str(&crate::yaml::emit(object));
    }
    out
}

/// The export as a JSON list, which kubectl accepts as well.
pub fn to_json(export: &Export) -> Value {
    json!({"apiVersion": "v1", "kind": "List", "items": export.objects})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(group: &str, resource: &str, value: Value) -> (String, String, Value) {
        (group.to_owned(), resource.to_owned(), value)
    }

    fn names(export: &Export) -> Vec<String> {
        export
            .objects
            .iter()
            .map(|object| {
                let metadata = &object["metadata"];
                let kind = text(object, &["kind"]);
                match text(metadata, &["namespace"]) {
                    "" => format!("{kind} {}", text(metadata, &["name"])),
                    namespace => format!("{kind} {namespace}/{}", text(metadata, &["name"])),
                }
            })
            .collect()
    }

    fn sample() -> Vec<(String, String, Value)> {
        vec![
            object(
                "apps",
                "deployments",
                json!({"kind": "Deployment", "metadata": {"name": "web", "namespace": "shop",
                    "uid": "1", "resourceVersion": "9", "generation": 2,
                    "creationTimestamp": "2026-12-30T10:00:00Z", "managedFields": [{}],
                    "annotations": {"deployment.kubernetes.io/revision": "2", "team": "a",
                        "kubectl.kubernetes.io/last-applied-configuration": "{}"}},
                    "spec": {"replicas": 2}, "status": {"readyReplicas": 2}}),
            ),
            object(
                "apps",
                "replicasets",
                json!({"kind": "ReplicaSet", "metadata": {"name": "web-1", "namespace": "shop",
                    "ownerReferences": [{"kind": "Deployment", "name": "web", "controller": true}]}}),
            ),
            object(
                "",
                "namespaces",
                json!({"kind": "Namespace", "metadata": {"name": "shop"},
                    "spec": {"finalizers": ["kubernetes"]}}),
            ),
            object(
                "",
                "namespaces",
                json!({"kind": "Namespace", "metadata": {"name": "default"}}),
            ),
            object(
                "",
                "services",
                json!({"kind": "Service", "metadata": {"name": "web", "namespace": "shop"},
                    "spec": {"clusterIP": "10.43.0.7", "clusterIPs": ["10.43.0.7"],
                        "selector": {"app": "web"}, "ports": [{"port": 80}]}}),
            ),
            object(
                "",
                "services",
                json!({"kind": "Service", "metadata": {"name": "db", "namespace": "shop"},
                    "spec": {"clusterIP": "None", "clusterIPs": ["None"]}}),
            ),
            object(
                "",
                "services",
                json!({"kind": "Service", "metadata": {"name": "kubernetes",
                    "namespace": "default"}}),
            ),
            object(
                "",
                "serviceaccounts",
                json!({"kind": "ServiceAccount", "metadata": {"name": "default",
                    "namespace": "shop"}}),
            ),
            object(
                "",
                "configmaps",
                json!({"kind": "ConfigMap", "metadata": {"name": "kube-root-ca.crt",
                    "namespace": "shop"}}),
            ),
            object(
                "",
                "configmaps",
                json!({"kind": "ConfigMap", "metadata": {"name": "settings", "namespace": "shop",
                    "labels": {}}, "data": {"a": "1"}}),
            ),
            object(
                "",
                "secrets",
                json!({"kind": "Secret", "metadata": {"name": "password", "namespace": "shop"},
                    "type": "Opaque", "data": {"p": "eA=="}}),
            ),
            object(
                "",
                "secrets",
                json!({"kind": "Secret", "metadata": {"name": "token", "namespace": "shop"},
                    "type": "kubernetes.io/service-account-token"}),
            ),
            object(
                "",
                "persistentvolumes",
                json!({"kind": "PersistentVolume", "metadata": {"name": "pvc-1",
                    "annotations": {"pv.kubernetes.io/provisioned-by": "kubelik.dev/local-path"}}}),
            ),
            object(
                "",
                "persistentvolumes",
                json!({"kind": "PersistentVolume", "metadata": {"name": "music"},
                    "spec": {"hostPath": {"path": "/srv/music"},
                        "claimRef": {"name": "music", "namespace": "shop"}}}),
            ),
            object(
                "",
                "persistentvolumeclaims",
                json!({"kind": "PersistentVolumeClaim", "metadata": {"name": "data",
                    "namespace": "shop", "finalizers": ["kubernetes.io/pvc-protection"],
                    "annotations": {"pv.kubernetes.io/bind-completed": "yes"}},
                    "spec": {"volumeName": "pvc-1"}}),
            ),
            object(
                "",
                "persistentvolumeclaims",
                json!({"kind": "PersistentVolumeClaim", "metadata": {"name": "music",
                    "namespace": "shop"}, "spec": {"volumeName": "music"}}),
            ),
            object(
                "rbac.authorization.k8s.io",
                "clusterroles",
                json!({"kind": "ClusterRole", "metadata": {"name": "admin",
                    "labels": {"kubernetes.io/bootstrapping": "rbac-defaults"}}}),
            ),
            object(
                "rbac.authorization.k8s.io",
                "clusterroles",
                json!({"kind": "ClusterRole", "metadata": {"name": "reader"}}),
            ),
            object(
                "networking.k8s.io",
                "ingressclasses",
                json!({"kind": "IngressClass", "metadata": {"name": "traefik",
                    "labels": {"kubelik.dev/addon": "ingress"}}}),
            ),
            object(
                "apiextensions.k8s.io",
                "customresourcedefinitions",
                json!({"kind": "CustomResourceDefinition",
                    "metadata": {"name": "crontabs.example.com"},
                    "spec": {"group": "example.com"}, "status": {"conditions": []}}),
            ),
            object(
                "example.com",
                "crontabs",
                json!({"kind": "CronTab", "metadata": {"name": "nightly", "namespace": "shop"}}),
            ),
            object(
                "helm.kubelik.dev",
                "helmcharts",
                json!({"kind": "HelmChart", "metadata": {"name": "blog", "namespace": "default",
                    "finalizers": ["helm.kubelik.dev/release"]},
                    "spec": {"chart": "blog", "targetNamespace": "shop"}}),
            ),
            object(
                "apps",
                "deployments",
                json!({"kind": "Deployment", "metadata": {"name": "blog", "namespace": "shop",
                    "annotations": {"meta.helm.sh/release-name": "blog",
                        "meta.helm.sh/release-namespace": "shop"}}}),
            ),
            object(
                "flowcontrol.apiserver.k8s.io",
                "flowschemas",
                json!({"kind": "FlowSchema", "metadata": {"name": "catch-all"}}),
            ),
            object(
                "networking.k8s.io",
                "servicecidrs",
                json!({"kind": "ServiceCIDR", "metadata": {"name": "kubernetes"}}),
            ),
            object(
                "batch",
                "jobs",
                json!({"kind": "Job", "metadata": {"name": "once", "namespace": "shop"},
                    "spec": {"selector": {"matchLabels": {"controller-uid": "1"}},
                        "template": {"metadata": {"labels": {"controller-uid": "1",
                            "job-name": "once", "app": "once"}}}}}),
            ),
            object(
                "",
                "pods",
                json!({"kind": "Pod", "metadata": {"name": "debug", "namespace": "shop"},
                    "spec": {"nodeName": "laptop", "serviceAccount": "default",
                        "volumes": [{"name": "kube-api-access-x1"}, {"name": "data"}],
                        "containers": [{"name": "c", "volumeMounts": [
                            {"name": "kube-api-access-x1"}, {"name": "data"}]}]}}),
            ),
            object(
                "",
                "services",
                json!({"kind": "Service", "metadata": {"name": "external", "namespace": "shop"},
                    "spec": {"ports": [{"port": 5432}]}}),
            ),
            object(
                "",
                "endpoints",
                json!({"kind": "Endpoints", "metadata": {"name": "external", "namespace": "shop"},
                    "subsets": [{"addresses": [{"ip": "192.0.2.4"}]}]}),
            ),
            object(
                "",
                "endpoints",
                json!({"kind": "Endpoints", "metadata": {"name": "web", "namespace": "shop"}}),
            ),
            object(
                "",
                "endpoints",
                json!({"kind": "Endpoints", "metadata": {"name": "kubernetes",
                    "namespace": "default"}}),
            ),
            object(
                "discovery.k8s.io",
                "endpointslices",
                json!({"kind": "EndpointSlice", "metadata": {"name": "web-x", "namespace": "shop",
                    "labels": {"endpointslice.kubernetes.io/managed-by":
                        "endpointslice-controller.k8s.io"}}}),
            ),
            object(
                "discovery.k8s.io",
                "endpointslices",
                json!({"kind": "EndpointSlice", "metadata": {"name": "external-1",
                    "namespace": "shop"}}),
            ),
            object(
                "",
                "configmaps",
                json!({"kind": "ConfigMap", "metadata": {"name": "notes", "namespace": "shop",
                    "ownerReferences": [{"kind": "Deployment", "name": "web"}]}}),
            ),
            object(
                "",
                "serviceaccounts",
                json!({"kind": "ServiceAccount", "metadata": {"name": "builder",
                    "namespace": "shop"}}),
            ),
            object(
                "",
                "serviceaccounts",
                json!({"kind": "ServiceAccount", "metadata": {"name": "default",
                    "namespace": "store"}, "imagePullSecrets": [{"name": "registry"}]}),
            ),
            object(
                "",
                "secrets",
                json!({"kind": "Secret", "metadata": {"name": "ci", "namespace": "shop",
                    "annotations": {"kubernetes.io/service-account.name": "builder",
                        "kubernetes.io/service-account.uid": "7"}},
                    "type": "kubernetes.io/service-account-token",
                    "data": {"token": "eA==", "ca.crt": "eA==", "namespace": "eA=="}}),
            ),
            object(
                "",
                "secrets",
                json!({"kind": "Secret", "metadata": {"name": "sh.helm.release.v1.blog.v1",
                    "namespace": "shop", "labels": {"owner": "helm", "name": "blog"}},
                    "type": "helm.sh/release.v1"}),
            ),
            object(
                "admissionregistration.k8s.io",
                "validatingwebhookconfigurations",
                json!({"kind": "ValidatingWebhookConfiguration", "metadata": {"name": "check"}}),
            ),
        ]
    }

    #[test]
    fn only_objects_of_people_remain_in_order() {
        let export = select(sample(), false);
        assert_eq!(
            names(&export),
            [
                "Namespace shop",
                "CustomResourceDefinition crontabs.example.com",
                "PersistentVolume music",
                "ClusterRole reader",
                "ConfigMap shop/notes",
                "ConfigMap shop/settings",
                "Endpoints shop/external",
                "PersistentVolumeClaim shop/data",
                "PersistentVolumeClaim shop/music",
                "ServiceAccount shop/builder",
                "ServiceAccount store/default",
                "Service shop/db",
                "Service shop/external",
                "Service shop/web",
                "EndpointSlice shop/external-1",
                "HelmChart default/blog",
                "Pod shop/debug",
                "Deployment shop/web",
                "Job shop/once",
                "CronTab shop/nightly",
                "ValidatingWebhookConfiguration check",
            ]
        );
        assert_eq!(export.secrets, ["shop/ci", "shop/password", "shop/token"]);
    }

    #[test]
    fn secrets_are_exported_only_if_wanted() {
        let export = select(sample(), true);
        assert!(names(&export).contains(&"Secret shop/password".to_owned()));
        assert!(
            !names(&export)
                .iter()
                .any(|name| name.contains("sh.helm.release"))
        );
        assert!(export.secrets.is_empty());
        let token = export
            .objects
            .iter()
            .find(|object| object["metadata"]["name"] == "ci");
        assert_eq!(
            token,
            Some(
                &json!({"kind": "Secret", "metadata": {"name": "ci", "namespace": "shop",
                "annotations": {"kubernetes.io/service-account.name": "builder"}},
                "type": "kubernetes.io/service-account-token"})
            )
        );
    }

    #[test]
    fn what_the_cluster_added_is_removed() {
        let export = select(sample(), false);
        let find = |kind: &str, name: &str| {
            export
                .objects
                .iter()
                .find(|object| object["kind"] == kind && object["metadata"]["name"] == name)
                .cloned()
                .unwrap_or_else(|| panic!("{kind} {name} is missing"))
        };
        assert_eq!(
            find("Deployment", "web"),
            json!({"kind": "Deployment", "metadata": {"name": "web", "namespace": "shop",
                "annotations": {"team": "a"}}, "spec": {"replicas": 2}})
        );
        assert_eq!(
            find("Namespace", "shop"),
            json!({"kind": "Namespace",
            "metadata": {"name": "shop"}})
        );
        assert_eq!(
            find("Service", "web")["spec"],
            json!({"selector": {"app": "web"}, "ports": [{"port": 80}]})
        );
        assert_eq!(find("Service", "db")["spec"]["clusterIP"], "None");
        assert_eq!(
            find("ConfigMap", "settings")["metadata"],
            json!({"name": "settings",
            "namespace": "shop"})
        );
        assert_eq!(find("PersistentVolumeClaim", "data")["spec"], json!({}));
        assert_eq!(
            find("PersistentVolumeClaim", "data")["metadata"],
            json!({"name": "data",
            "namespace": "shop"})
        );
        assert_eq!(
            find("PersistentVolumeClaim", "music")["spec"]["volumeName"],
            "music"
        );
        assert!(find("PersistentVolume", "music")["spec"]["claimRef"].is_null());
        assert_eq!(
            find("Job", "once")["spec"],
            json!({"template": {"metadata": {"labels": {"app": "once"}}}})
        );
        assert_eq!(
            find("Pod", "debug")["spec"],
            json!({"volumes": [{"name": "data"}],
                "containers": [{"name": "c", "volumeMounts": [{"name": "data"}]}]})
        );
        assert!(find("HelmChart", "blog")["metadata"]["finalizers"].is_null());
        assert!(find("CustomResourceDefinition", "crontabs.example.com")["status"].is_null());
    }

    #[test]
    fn the_yaml_has_one_document_for_each_object() {
        let export = select(sample(), false);
        let text = to_yaml(&export, "first line\nsecond line");
        assert!(
            text.starts_with("# first line\n# second line\n---\nkind: Namespace\n"),
            "{text}"
        );
        let documents: Vec<&str> = text.split("---\n").skip(1).collect();
        assert_eq!(documents.len(), export.objects.len());
        for (document, object) in documents.iter().zip(&export.objects) {
            assert_eq!(crate::yaml::parse(document).as_ref(), Ok(object));
        }
    }
}
