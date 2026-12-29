//! How Pods get their ServiceAccount.

use serde_json::{Value, json};

use super::document::{at, items, random_suffix, text};

pub(crate) const DEFAULT: &str = "default";
/// Every namespace has a ConfigMap with this name, which contains the certificate authority.
pub(crate) const CA_MAP: &str = "kube-root-ca.crt";
/// Where client libraries look for their credentials.
const MOUNT_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount";
/// One hour, and some time for clients that read the file late. Upstream uses the same number.
const LIFETIME: i64 = 3607;

/// The name of the ServiceAccount that a new Pod asks for.
pub(super) fn name_of(pod: &Value) -> &str {
    // The second name is outdated.
    let mut names = ["serviceAccountName", "serviceAccount"].iter();
    let name = names.find_map(|key| {
        let name = text(pod, &["spec", key]);
        (!name.is_empty()).then_some(name)
    });
    name.unwrap_or(DEFAULT)
}

/// Complete a new Pod with the settings of its ServiceAccount, and give its containers a token.
pub(super) fn apply(pod: &mut Value, account: &Value) {
    let name = account["metadata"]["name"].clone();
    let Some(spec) = pod.get_mut("spec").filter(|spec| spec.is_object()) else {
        return;
    };
    spec["serviceAccountName"] = name.clone();
    spec["serviceAccount"] = name;
    let secrets = items(at(account, &["imagePullSecrets"]));
    if items(at(spec, &["imagePullSecrets"])).is_empty() && !secrets.is_empty() {
        spec["imagePullSecrets"] = secrets.into();
    }

    let key = "automountServiceAccountToken";
    let wants_token = at(spec, &[key]).as_bool().or(at(account, &[key]).as_bool());
    if wants_token == Some(false) {
        return;
    }
    let volume = format!("kube-api-access-{}", random_suffix());
    let mut is_used = false;
    for list in ["initContainers", "containers"] {
        let containers = spec.get_mut(list).and_then(Value::as_array_mut);
        for container in containers.into_iter().flatten() {
            let mut mounts = items(at(container, &["volumeMounts"])).to_vec();
            if !container.is_object() || mounts.iter().any(|mount| mount["mountPath"] == MOUNT_PATH)
            {
                continue;
            }
            is_used = true;
            mounts.push(json!({"name": volume, "mountPath": MOUNT_PATH, "readOnly": true}));
            container["volumeMounts"] = mounts.into();
        }
    }
    if !is_used {
        return;
    }
    let mut volumes = items(at(spec, &["volumes"])).to_vec();
    let namespace = json!({"path": "namespace", "fieldRef": {"fieldPath": "metadata.namespace"}});
    volumes.push(json!({"name": volume, "projected": {"sources": [
        {"serviceAccountToken": {"path": "token", "expirationSeconds": LIFETIME}},
        {"configMap": {"name": CA_MAP, "items": [{"key": "ca.crt", "path": "ca.crt"}]}},
        {"downwardAPI": {"items": [namespace]}},
    ]}}));
    spec["volumes"] = volumes.into();
}
