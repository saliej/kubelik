//! PersistentVolumes, the claims for them, and what describes storage.

use serde_json::{Value, json};

use super::document::{at, is_deleting, items, name, parse_timestamp, set_default, text};
use super::error::Cause;
use super::validation::{
    SUBDOMAIN_RULE, is_dns_subdomain, is_qualified_name, one_of, quantity, validate_selector,
};

pub(super) const GROUP: &str = "storage.k8s.io";
const DEFAULT_ANNOTATION: &str = "storageclass.kubernetes.io/is-default-class";
/// The older name of the same annotation, which upstream still accepts.
const BETA_ANNOTATION: &str = "storageclass.beta.kubernetes.io/is-default-class";
/// Keep objects while something uses them.
pub(crate) const CLAIM_FINALIZER: &str = "kubernetes.io/pvc-protection";
pub(crate) const VOLUME_FINALIZER: &str = "kubernetes.io/pv-protection";

/// How much the files of a claim take. Set by the agent.
pub(crate) const USED_ANNOTATION: &str = "kubelik.dev/used";

const ACCESS_MODES: [&str; 4] = [
    "ReadOnlyMany",
    "ReadWriteMany",
    "ReadWriteOnce",
    "ReadWriteOncePod",
];
const PATH_TYPES: [&str; 7] = [
    "BlockDevice",
    "CharDevice",
    "Directory",
    "DirectoryOrCreate",
    "File",
    "FileOrCreate",
    "Socket",
];
const VOLUME_MODES: [&str; 2] = ["Block", "Filesystem"];
const IMMUTABLE: &str = "field is immutable";
/// Fields of a volume that do not say where its data is.
const COMMON_FIELDS: [&str; 9] = [
    "accessModes",
    "capacity",
    "claimRef",
    "mountOptions",
    "nodeAffinity",
    "persistentVolumeReclaimPolicy",
    "storageClassName",
    "volumeAttributesClassName",
    "volumeMode",
];

fn add_finalizer(object: &mut Value, finalizer: &str) {
    let mut finalizers = items(at(object, &["metadata", "finalizers"])).to_vec();
    if !finalizers.iter().any(|entry| entry == finalizer) {
        finalizers.push(finalizer.into());
        object["metadata"]["finalizers"] = finalizers.into();
    }
}

/// Where the data of a volume is: the name of the type, and its settings.
fn sources(volume: &Value) -> impl Iterator<Item = (&str, &Value)> {
    let fields = at(volume, &["spec"]).as_object().into_iter().flatten();
    fields
        .filter(|(key, value)| !value.is_null() && !COMMON_FIELDS.contains(&key.as_str()))
        .map(|(key, value)| (key.as_str(), value))
}

pub(super) fn prepare_volume(volume: &mut Value) {
    volume["status"] = json!({"phase": "Pending"});
    add_finalizer(volume, VOLUME_FINALIZER);
}

pub(super) fn set_volume_defaults(volume: &mut Value) {
    let spec = &mut volume["spec"];
    if !spec.is_object() {
        return;
    }
    set_default(spec, "persistentVolumeReclaimPolicy", "Retain");
    set_default(spec, "volumeMode", "Filesystem");
    if let Some(path) = spec.get_mut("hostPath").filter(|path| path.is_object()) {
        set_default(path, "type", "");
    }
}

pub(super) fn validate_volume(volume: &Value, causes: &mut Vec<Cause>) {
    let spec = at(volume, &["spec"]);
    let capacity = at(spec, &["capacity", "storage"]);
    if capacity.is_null() {
        causes.push(Cause::required("spec.capacity", ""));
    } else if quantity(capacity).is_none_or(|amount| amount <= 0.0) {
        let detail = "must be greater than zero";
        causes.push(Cause::invalid("spec.capacity[storage]", capacity, detail));
    }
    validate_common(spec, "spec", causes);
    one_of(
        spec,
        &["persistentVolumeReclaimPolicy"],
        "spec.persistentVolumeReclaimPolicy",
        &["Delete", "Recycle", "Retain"],
        causes,
    );
    match sources(volume).count() {
        0 => causes.push(Cause::required("spec", "must specify a volume type")),
        1 => {}
        _ => {
            let detail = "may not specify more than 1 volume type";
            causes.push(Cause::forbidden("spec", detail));
        }
    }
    for (kind, source) in sources(volume).filter(|(kind, _)| ["hostPath", "local"].contains(kind)) {
        validate_path(source, &format!("spec.{kind}"), causes);
        if kind == "local" && at(spec, &["nodeAffinity", "required"]).is_null() {
            let detail = "Local volume requires node affinity";
            causes.push(Cause::required("spec.nodeAffinity", detail));
        }
    }
    for (_, source) in sources(volume).filter(|(kind, _)| *kind == "csi") {
        for key in ["driver", "volumeHandle"] {
            if text(source, &[key]).is_empty() {
                causes.push(Cause::required(format!("spec.csi.{key}"), ""));
            }
        }
    }
}

pub(super) fn validate_volume_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let source = |volume| sources(volume).map(|(kind, value)| (kind.to_owned(), value.clone()));
    if !source(new).eq(source(old)) {
        let detail = "spec.persistentvolumesource is immutable after creation";
        causes.push(Cause::forbidden("spec.persistentvolumesource", detail));
    }
    let affinity = |volume| at(volume, &["spec", "nodeAffinity"]);
    if !affinity(old).is_null() && affinity(new) != affinity(old) {
        causes.push(Cause::invalid(
            "spec.nodeAffinity",
            affinity(new),
            IMMUTABLE,
        ));
    }
    let mode = |volume| at(volume, &["spec", "volumeMode"]);
    if mode(new) != mode(old) {
        causes.push(Cause::invalid("spec.volumeMode", mode(new), IMMUTABLE));
    }
}

pub(super) fn prepare_claim(claim: &mut Value) {
    claim["status"] = json!({"phase": "Pending"});
    add_finalizer(claim, CLAIM_FINALIZER);
}

pub(super) fn set_claim_defaults(claim: &mut Value) {
    if claim["spec"].is_object() {
        set_default(&mut claim["spec"], "volumeMode", "Filesystem");
    }
}

pub(super) fn validate_claim(claim: &Value, causes: &mut Vec<Cause>) {
    validate_claim_spec(at(claim, &["spec"]), "spec", causes);
}

/// Check the path of a volume on the node, and what has to be there.
pub(super) fn validate_path(source: &Value, field: &str, causes: &mut Vec<Cause>) {
    let path = text(source, &["path"]);
    let path_field = format!("{field}.path");
    if path.is_empty() {
        causes.push(Cause::required(path_field, ""));
    } else if path.split('/').any(|part| part == "..") {
        let detail = "must not contain '..'";
        causes.push(Cause::invalid(path_field, &source["path"], detail));
    }
    // Volumes of the type `local` do not have this field.
    if source["type"] != "" {
        one_of(
            source,
            &["type"],
            &format!("{field}.type"),
            &PATH_TYPES,
            causes,
        );
    }
}

/// Check the specification of a claim, which can also be part of a template.
pub(super) fn validate_claim_spec(spec: &Value, field: &str, causes: &mut Vec<Cause>) {
    validate_common(spec, field, causes);
    let requested = at(spec, &["resources", "requests", "storage"]);
    let request_field = format!("{field}.resources[storage]");
    if requested.is_null() {
        causes.push(Cause::required(request_field, ""));
    } else if quantity(requested).is_none_or(|amount| amount <= 0.0) {
        let detail = "must be greater than zero";
        causes.push(Cause::invalid(request_field, requested, detail));
    }
    let selector = at(spec, &["selector"]);
    validate_selector(selector, &format!("{field}.selector"), causes);
}

/// Check what volumes and claims have in common.
fn validate_common(spec: &Value, field: &str, causes: &mut Vec<Cause>) {
    let modes = items(at(spec, &["accessModes"]));
    let modes_field = format!("{field}.accessModes");
    if modes.is_empty() {
        let detail = "at least 1 access mode is required";
        causes.push(Cause::required(&modes_field, detail));
    }
    for (index, mode) in modes.iter().enumerate() {
        let mode = mode.as_str().unwrap_or_default();
        if !ACCESS_MODES.contains(&mode) {
            let field = format!("{modes_field}[{index}]");
            causes.push(Cause::unsupported(field, mode, &ACCESS_MODES));
        }
    }
    if modes.len() > 1 && modes.iter().any(|mode| mode == "ReadWriteOncePod") {
        let detail = "may not use ReadWriteOncePod with other access modes";
        causes.push(Cause::forbidden(&modes_field, detail));
    }
    one_of(
        spec,
        &["volumeMode"],
        &format!("{field}.volumeMode"),
        &VOLUME_MODES,
        causes,
    );
    let class = at(spec, &["storageClassName"]);
    let class_name = class.as_str().unwrap_or_default();
    if !class_name.is_empty() && !is_dns_subdomain(class_name) {
        let field = format!("{field}.storageClassName");
        causes.push(Cause::invalid(field, class, SUBDOMAIN_RULE));
    }
}

pub(super) fn validate_claim_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let comparable = |claim: &Value| {
        let mut spec = at(claim, &["spec"]).clone();
        if let Some(fields) = spec.as_object_mut() {
            fields.remove("volumeAttributesClassName");
        }
        if let Some(requests) = spec
            .get_mut("resources")
            .and_then(|resources| resources.get_mut("requests"))
            .and_then(Value::as_object_mut)
        {
            requests.remove("storage");
        }
        // These are decided once, after the creation of the claim.
        for key in ["storageClassName", "volumeName"] {
            let is_open = match &old["spec"][key] {
                Value::Null => true,
                previous => key == "volumeName" && previous == "",
            };
            if is_open && let Some(fields) = spec.as_object_mut() {
                fields.remove(key);
            }
        }
        spec
    };
    let bound = |claim: &Value| text(claim, &["status", "phase"]) == "Bound";
    if comparable(new) != comparable(old) {
        let detail = "spec is immutable after creation except resources.requests and \
                      volumeAttributesClassName for bound claims";
        causes.push(Cause::forbidden("spec", detail));
    }
    let (wanted, previous) = (requested(new), requested(old));
    if wanted == previous {
        return;
    }
    let field = "spec.resources.requests.storage";
    if !bound(old) {
        let detail = "only a bound claim can be resized";
        causes.push(Cause::forbidden(field, detail));
    }
    // A request that was too large can be corrected.
    let present = quantity(at(old, &["status", "capacity", "storage"])).unwrap_or(previous);
    if wanted < previous && wanted <= present {
        let detail = "field can not be less than status.capacity";
        causes.push(Cause::forbidden(field, detail));
    }
}

/// How many bytes a claim asks for.
pub(crate) fn requested(claim: &Value) -> f64 {
    let amount = at(claim, &["spec", "resources", "requests", "storage"]);
    quantity(amount).unwrap_or(0.0)
}

/// Whether a changed claim needs a class that allows larger volumes.
pub(super) fn is_expansion(new: &Value, old: &Value) -> bool {
    requested(new) > requested(old)
}

pub(crate) fn is_default_class(class: &Value) -> bool {
    [DEFAULT_ANNOTATION, BETA_ANNOTATION]
        .iter()
        .any(|key| text(class, &["metadata", "annotations", key]) == "true")
}

/// The class for claims that do not name one. If there are several, the newest one wins.
pub(crate) fn default_class(classes: &[Value]) -> Option<&str> {
    let defaults = classes
        .iter()
        .filter(|class| is_default_class(class) && !is_deleting(class));
    defaults
        .max_by_key(|class| {
            let created = parse_timestamp(text(class, &["metadata", "creationTimestamp"]));
            (created, std::cmp::Reverse(name(class)))
        })
        .map(name)
}

/// Whether a claim leaves the choice of the class to the cluster. An empty name is a decision against
/// all classes.
pub(crate) fn wants_default_class(claim: &Value) -> bool {
    at(claim, &["spec", "storageClassName"]).is_null()
}

pub(super) fn set_class_defaults(class: &mut Value) {
    set_default(class, "reclaimPolicy", "Delete");
    set_default(class, "volumeBindingMode", "Immediate");
}

pub(super) fn validate_class(class: &Value, causes: &mut Vec<Cause>) {
    let provisioner = text(class, &["provisioner"]);
    if provisioner.is_empty() {
        causes.push(Cause::required("provisioner", ""));
    } else if !is_qualified_name(&provisioner.to_lowercase()) {
        let detail = "must be a name with an optional domain, for example example.com/disk";
        causes.push(Cause::invalid("provisioner", &class["provisioner"], detail));
    }
    let modes = ["Immediate", "WaitForFirstConsumer"];
    let policies = ["Delete", "Retain"];
    for (key, options) in [("volumeBindingMode", modes), ("reclaimPolicy", policies)] {
        one_of(class, &[key], key, &options, causes);
    }
}

pub(super) fn validate_class_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let empty = json!({});
    let or_empty = |value| match value {
        &Value::Null => &empty,
        value => value,
    };
    if or_empty(at(new, &["parameters"])) != or_empty(at(old, &["parameters"])) {
        let detail = "updates to parameters are forbidden.";
        causes.push(Cause::forbidden("parameters", detail));
    }
    for key in ["provisioner", "reclaimPolicy", "volumeBindingMode"] {
        if new[key] != old[key] {
            causes.push(Cause::invalid(key, &new[key], IMMUTABLE));
        }
    }
}

pub(super) fn validate_attributes_class(class: &Value, causes: &mut Vec<Cause>) {
    if text(class, &["driverName"]).is_empty() {
        causes.push(Cause::required("driverName", ""));
    }
    let parameters = at(class, &["parameters"]).as_object();
    if parameters.is_none_or(serde_json::Map::is_empty) {
        let detail = "must contain at least one key/value pair";
        causes.push(Cause::required("parameters", detail));
    }
}

pub(super) fn validate_attributes_class_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    for key in ["driverName", "parameters"] {
        if at(new, &[key]) != at(old, &[key]) {
            causes.push(Cause::invalid(key, at(new, &[key]), IMMUTABLE));
        }
    }
}

pub(super) fn set_driver_defaults(driver: &mut Value) {
    if !driver["spec"].is_object() {
        return;
    }
    let spec = &mut driver["spec"];
    for (key, value) in [
        ("attachRequired", true),
        ("podInfoOnMount", false),
        ("storageCapacity", false),
        ("requiresRepublish", false),
        ("seLinuxMount", false),
    ] {
        set_default(spec, key, value);
    }
    set_default(spec, "fsGroupPolicy", "ReadWriteOnceWithFSType");
    if items(at(spec, &["volumeLifecycleModes"])).is_empty() {
        spec["volumeLifecycleModes"] = json!(["Persistent"]);
    }
}

pub(super) fn validate_driver(driver: &Value, causes: &mut Vec<Cause>) {
    let policies = ["File", "None", "ReadWriteOnceWithFSType"];
    let field = "spec.fsGroupPolicy";
    one_of(driver, &["spec", "fsGroupPolicy"], field, &policies, causes);
    let modes = items(at(driver, &["spec", "volumeLifecycleModes"]));
    for (index, mode) in modes.iter().enumerate() {
        let mode = mode.as_str().unwrap_or_default();
        let modes = ["Ephemeral", "Persistent"];
        if !modes.contains(&mode) {
            let field = format!("spec.volumeLifecycleModes[{index}]");
            causes.push(Cause::unsupported(field, mode, &modes));
        }
    }
}

pub(super) fn validate_node(node: &Value, causes: &mut Vec<Cause>) {
    let mut names = Vec::new();
    for (index, driver) in items(at(node, &["spec", "drivers"])).iter().enumerate() {
        let field = format!("spec.drivers[{index}]");
        for key in ["name", "nodeID"] {
            if text(driver, &[key]).is_empty() {
                causes.push(Cause::required(format!("{field}.{key}"), ""));
            }
        }
        if names.contains(&&driver["name"]) {
            causes.push(Cause::duplicate(
                format!("{field}.name"),
                text(driver, &["name"]),
            ));
        }
        names.push(&driver["name"]);
    }
}

pub(super) fn validate_capacity(capacity: &Value, causes: &mut Vec<Cause>) {
    let class = at(capacity, &["storageClassName"]);
    if !class.as_str().is_some_and(is_dns_subdomain) {
        causes.push(Cause::invalid("storageClassName", class, SUBDOMAIN_RULE));
    }
    for key in ["capacity", "maximumVolumeSize"] {
        let amount = at(capacity, &[key]);
        if !amount.is_null() && quantity(amount).is_none_or(|amount| amount < 0.0) {
            let detail = "must be greater than or equal to 0";
            causes.push(Cause::invalid(key, amount, detail));
        }
    }
}

pub(super) fn validate_capacity_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    for key in ["nodeTopology", "storageClassName"] {
        if at(new, &[key]) != at(old, &[key]) {
            causes.push(Cause::invalid(key, at(new, &[key]), IMMUTABLE));
        }
    }
}

pub(super) fn prepare_attachment(attachment: &mut Value) {
    attachment["status"] = json!({"attached": false});
}

pub(super) fn validate_attachment(attachment: &Value, causes: &mut Vec<Cause>) {
    let spec = at(attachment, &["spec"]);
    for key in ["attacher", "nodeName"] {
        if text(spec, &[key]).is_empty() {
            causes.push(Cause::required(format!("spec.{key}"), ""));
        }
    }
    let source = at(spec, &["source"]);
    let is_set = |key| !at(source, &[key]).is_null();
    if is_set("inlineVolumeSpec") == is_set("persistentVolumeName") {
        let detail = "must specify exactly one of inlineVolumeSpec and persistentVolumeName";
        causes.push(Cause::required("spec.source", detail));
    }
}

pub(super) fn validate_attachment_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    if new["spec"] != old["spec"] {
        causes.push(Cause::invalid("spec", &new["spec"], IMMUTABLE));
    }
}

/// Check a volume of a Pod that leads to a claim.
pub(super) fn validate_pod_volume(volume: &Value, field: &str, causes: &mut Vec<Cause>) {
    let claim = at(volume, &["persistentVolumeClaim"]);
    if !claim.is_null() && text(claim, &["claimName"]).is_empty() {
        let field = format!("{field}.persistentVolumeClaim.claimName");
        causes.push(Cause::required(field, ""));
    }
    let ephemeral = at(volume, &["ephemeral"]);
    if ephemeral.is_null() {
        return;
    }
    let field = format!("{field}.ephemeral.volumeClaimTemplate");
    let template = at(ephemeral, &["volumeClaimTemplate"]);
    if template.is_null() {
        causes.push(Cause::required(field, ""));
    } else {
        validate_claim_spec(at(template, &["spec"]), &format!("{field}.spec"), causes);
    }
}

pub(super) fn set_pod_volume_defaults(volume: &mut Value) {
    let template = volume
        .get_mut("ephemeral")
        .and_then(|source| source.get_mut("volumeClaimTemplate"));
    if let Some(template) = template {
        set_claim_defaults(template);
    }
}

/// The access modes in the short form that kubectl shows.
pub(super) fn access_modes(modes: &Value) -> String {
    let short = |mode: &Value| match mode.as_str() {
        Some("ReadWriteOnce") => "RWO",
        Some("ReadOnlyMany") => "ROX",
        Some("ReadWriteMany") => "RWX",
        Some("ReadWriteOncePod") => "RWOP",
        _ => "",
    };
    let modes: Vec<_> = items(modes).iter().map(short).collect();
    modes.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(validate: impl Fn(&mut Vec<Cause>)) -> Vec<String> {
        let mut causes = Vec::new();
        validate(&mut causes);
        causes.into_iter().map(|cause| cause.field).collect()
    }

    fn claim(change: Value) -> Value {
        let mut spec = json!({
            "accessModes": ["ReadWriteOnce"],
            "resources": {"requests": {"storage": "1Gi"}},
        });
        for (key, value) in change.as_object().expect("object") {
            spec[key] = value.clone();
        }
        json!({"spec": spec, "status": {"phase": "Bound", "capacity": {"storage": "1Gi"}}})
    }

    #[test]
    fn claims_are_checked() {
        for (change, field) in [
            (json!({"accessModes": []}), "spec.accessModes"),
            (json!({"accessModes": ["Often"]}), "spec.accessModes[0]"),
            (
                json!({"accessModes": ["ReadWriteOncePod", "ReadOnlyMany"]}),
                "spec.accessModes",
            ),
            (json!({"resources": {}}), "spec.resources[storage]"),
            (
                json!({"resources": {"requests": {"storage": "0"}}}),
                "spec.resources[storage]",
            ),
            (json!({"volumeMode": "Tape"}), "spec.volumeMode"),
            (json!({"storageClassName": "A b"}), "spec.storageClassName"),
        ] {
            let claim = claim(change);
            assert_eq!(fields(|causes| validate_claim(&claim, causes)), [field]);
        }
        let good = claim(json!({"storageClassName": ""}));
        assert!(fields(|causes| validate_claim(&good, causes)).is_empty());
    }

    #[test]
    fn claims_only_change_in_some_ways() {
        let size = |size: &str| claim(json!({"resources": {"requests": {"storage": size}}}));
        let old = claim(json!({}));
        let check =
            |new: &Value, old: &Value| fields(|causes| validate_claim_update(new, old, causes));
        for change in [
            json!({"volumeName": "a"}),
            json!({"storageClassName": "fast"}),
        ] {
            assert!(check(&claim(change.clone()), &old).is_empty(), "{change}");
            // Both can only be decided once.
            assert_eq!(check(&old, &claim(change)), ["spec"]);
        }
        assert!(check(&size("2Gi"), &old).is_empty());
        assert!(is_expansion(&size("2Gi"), &old));
        let field = "spec.resources.requests.storage";
        assert_eq!(check(&size("1Mi"), &old), [field]);
        // The volume did not become larger yet.
        assert!(check(&size("2Gi"), &size("3Gi")).is_empty());
        let mut waiting = old.clone();
        waiting["status"] = json!({"phase": "Pending"});
        assert_eq!(check(&size("2Gi"), &waiting), [field]);
        let modes = claim(json!({"accessModes": ["ReadOnlyMany"]}));
        assert_eq!(check(&modes, &old), ["spec"]);
    }

    #[test]
    fn volumes_are_checked() {
        let volume = |change: Value| {
            let mut spec = json!({
                "accessModes": ["ReadWriteOnce"],
                "capacity": {"storage": "1Gi"},
                "persistentVolumeReclaimPolicy": "Retain",
            });
            for (key, value) in change.as_object().expect("object") {
                spec[key] = value.clone();
            }
            json!({"spec": spec})
        };
        let check = |change: Value| {
            let volume = volume(change);
            fields(|causes| validate_volume(&volume, causes))
        };
        assert!(check(json!({"hostPath": {"path": "/data"}})).is_empty());
        assert_eq!(check(json!({})), ["spec"]);
        assert_eq!(
            check(json!({"hostPath": {"path": "/a/../b"}})),
            ["spec.hostPath.path"]
        );
        assert_eq!(
            check(json!({"local": {"path": "/a"}})),
            ["spec.nodeAffinity"]
        );
        assert_eq!(
            check(json!({"hostPath": {"path": "/a"}, "nfs": {"path": "/a", "server": "b"}})),
            ["spec"]
        );
        let (old, new) = (
            volume(json!({"hostPath": {"path": "/a"}})),
            volume(json!({"hostPath": {"path": "/b"}})),
        );
        assert_eq!(
            fields(|causes| validate_volume_update(&new, &old, causes)),
            ["spec.persistentvolumesource"]
        );
    }
}
