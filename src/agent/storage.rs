//! Volumes in directories of the node.
//!
//! Each volume is a directory below `storage` in the data directory, or below the one that the
//! StorageClass names. The size of a volume is not enforced. Instead, the claims show how much their
//! files take.

use std::collections::HashMap;
use std::convert::Infallible;
use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, CWD, StatxAttributes, StatxFlags, statx};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};

use super::{Error, Node, RETRY, blocking};
use crate::api::document::{at, is_deleting, items, name, text};
use crate::api::storage::{USED_ANNOTATION, VOLUME_FINALIZER, requested};
use crate::api::{
    ApiError, DeleteOptions, FieldValidation, Filter, PERSISTENT_VOLUME_CLAIMS, PERSISTENT_VOLUMES,
    Part, PatchType, Registry, Resource, STORAGE_CLASSES, Scope, quantity, quantity_text,
};
use crate::controllers::{
    EventKind, NODE_ANNOTATION, PROVISIONED_ANNOTATION, PROVISIONER_ANNOTATION, changed_since,
    record, record_once,
};
use crate::{files, tree};

/// The name in StorageClasses.
const PROVISIONER: &str = "kubelik.dev/local-path";
/// Keeps a volume until its directory is gone.
const FINALIZER: &str = "kubelik.dev/local-path";
const WATCHED: [&Resource; 3] = [
    &PERSISTENT_VOLUME_CLAIMS,
    &PERSISTENT_VOLUMES,
    &STORAGE_CLASSES,
];
/// The times between two measurements of a volume. They become longer, because most volumes change
/// the most when they are new.
const MEASURE_FIRST: Duration = Duration::from_secs(15);
const MEASURE_LAST: Duration = Duration::from_mins(10);
/// The longest name of a file in Linux.
const MAX_NAME: usize = 255;

fn annotation<'a>(object: &'a Value, key: &str) -> &'a str {
    text(object, &["metadata", "annotations", key])
}

fn uid(object: &Value) -> &str {
    text(object, &["metadata", "uid"])
}

fn scope_of(resource: &'static Resource, object: &Value) -> Scope {
    let namespace = text(object, &["metadata", "namespace"]);
    Scope {
        resource,
        namespace: resource.namespaced.then(|| namespace.to_owned()),
    }
}

fn list(registry: &Registry, resource: &'static Resource) -> Result<Vec<Value>, ApiError> {
    let scope = Scope {
        resource,
        namespace: None,
    };
    Ok(registry.list(&scope, &Filter::default())?.0)
}

fn patch(
    registry: &Registry,
    resource: &'static Resource,
    object: &Value,
    part: Part,
    mut patch: Value,
) -> Result<(), ApiError> {
    patch["metadata"]["uid"] = object["metadata"]["uid"].clone();
    let scope = scope_of(resource, object);
    let (kind, validation) = (PatchType::Merge, FieldValidation::Ignore);
    let result = registry.patch(&scope, name(object), part, kind, &patch, validation);
    result.map(drop)
}

/// Whether this module created a volume.
fn is_own(volume: &Value) -> bool {
    annotation(volume, PROVISIONED_ANNOTATION) == PROVISIONER
}

/// Create and remove volumes until something unexpected happens.
pub(super) async fn provide(node: Arc<Node>) -> Result<Infallible, Error> {
    let mut revisions = node.registry.store().revisions();
    loop {
        let mut position = *revisions.borrow_and_update();
        let worker = node.clone();
        let is_done = blocking(move || worker.provide()).await?;
        let wait = async {
            loop {
                revisions.changed().await?;
                let (registry, after) = (node.registry.clone(), position);
                let check = move || changed_since(&registry, &WATCHED, after);
                match tokio::task::spawn_blocking(check).await? {
                    Ok((false, current)) => position = current,
                    // Without the history, only a new pass can tell.
                    _ => return Ok::<_, Error>(()),
                }
            }
        };
        if is_done {
            wait.await?;
        } else if let Ok(result) = timeout(RETRY, wait).await {
            result?;
        }
    }
}

impl Node {
    /// Do what claims and volumes ask for. Returns whether nothing has to be repeated.
    fn provide(&self) -> Result<bool, ApiError> {
        let registry = &self.registry;
        let claims = list(registry, &PERSISTENT_VOLUME_CLAIMS)?;
        let volumes = list(registry, &PERSISTENT_VOLUMES)?;
        let mut is_done = true;
        let mut check = |object: &Value, reason: &str, result: Result<(), String>| {
            if let Err(message) = result {
                let kind = EventKind::Warning;
                record_once(registry, object, PROVISIONER, kind, reason, &message);
                debug!("{} {}: {message}", text(object, &["kind"]), name(object));
                is_done = false;
            }
        };
        let is_waiting = |claim: &&Value| {
            let node = annotation(claim, NODE_ANNOTATION);
            annotation(claim, PROVISIONER_ANNOTATION) == PROVISIONER
                && text(claim, &["spec", "volumeName"]).is_empty()
                && !is_deleting(claim)
                && (node.is_empty() || node == self.name)
        };
        if claims.iter().any(|claim| is_waiting(&claim)) {
            let classes = list(registry, &STORAGE_CLASSES)?;
            for claim in claims.iter().filter(is_waiting) {
                let result = self.create_volume(claim, &classes, &volumes);
                check(claim, "ProvisioningFailed", result);
            }
        }
        for volume in volumes.iter().filter(|volume| is_own(volume)) {
            if is_deleting(volume) {
                check(volume, "VolumeFailedDelete", self.remove_volume(volume));
                continue;
            }
            let policy = text(volume, &["spec", "persistentVolumeReclaimPolicy"]);
            if text(volume, &["status", "phase"]) == "Released" && policy == "Delete" {
                // The finalizer keeps the volume until its directory is gone.
                let options = DeleteOptions {
                    uid: Some(uid(volume).to_owned()),
                    ..DeleteOptions::default()
                };
                let scope = scope_of(&PERSISTENT_VOLUMES, volume);
                let result = registry.delete(&scope, name(volume), &options);
                let result = result.map(drop).map_err(|error| error.message);
                check(volume, "VolumeFailedDelete", result);
                continue;
            }
            let mut claims = claims.iter();
            if let Some(claim) = claims.find(|claim| uses(claim, volume)) {
                let result = expand(registry, claim, volume);
                let result = result.map_err(|error| error.message);
                check(claim, "VolumeResizeFailed", result);
            }
        }
        Ok(is_done)
    }

    fn create_volume(
        &self,
        claim: &Value,
        classes: &[Value],
        volumes: &[Value],
    ) -> Result<(), String> {
        let volume_name = format!("pvc-{}", uid(claim));
        if volumes.iter().any(|volume| name(volume) == volume_name) {
            // The controller is about to connect both.
            return Ok(());
        }
        let class_name = text(claim, &["spec", "storageClassName"]);
        let class = classes.iter().find(|class| name(class) == class_name);
        let class = class.ok_or_else(|| format!("StorageClass {class_name:?} not found"))?;
        check_support(claim, class)?;
        let (namespace, claim_name) = (text(claim, &["metadata", "namespace"]), name(claim));
        let directory = format!("{volume_name}_{namespace}_{claim_name}");
        // Names of objects only consist of ASCII characters.
        let directory: String = directory.chars().take(MAX_NAME).collect();
        let path = self.storage_directory(class)?.join(directory);
        create_directory(&path).map_err(|error| format!("cannot create {path:?}: {error}"))?;

        let volume = json!({
            "metadata": {
                "name": volume_name,
                "annotations": {PROVISIONED_ANNOTATION: PROVISIONER},
                "finalizers": [FINALIZER],
            },
            "spec": {
                "accessModes": claim["spec"]["accessModes"],
                "capacity": {"storage": claim["spec"]["resources"]["requests"]["storage"]},
                "claimRef": {
                    "apiVersion": "v1",
                    "kind": "PersistentVolumeClaim",
                    "namespace": namespace,
                    "name": claim_name,
                    "uid": uid(claim),
                    "resourceVersion": claim["metadata"]["resourceVersion"],
                },
                "local": {"path": path},
                "nodeAffinity": {"required": {"nodeSelectorTerms": [{"matchExpressions": [{
                    "key": "kubernetes.io/hostname",
                    "operator": "In",
                    "values": [self.name],
                }]}]}},
                "persistentVolumeReclaimPolicy": class["reclaimPolicy"],
                "storageClassName": class_name,
                "volumeMode": "Filesystem",
            },
        });
        let scope = Scope {
            resource: &PERSISTENT_VOLUMES,
            namespace: None,
        };
        let created = self
            .registry
            .create(&scope, volume, FieldValidation::Ignore);
        match created {
            Err(error) if error.reason != "AlreadyExists" => {
                // Only an empty directory disappears.
                let _ = fs::remove_dir(&path);
                return Err(error.message);
            }
            _ => {}
        }
        info!("created volume {volume_name} for claim {namespace}/{claim_name}");
        let message = format!("Successfully provisioned volume {volume_name}");
        let (kind, reason) = (EventKind::Normal, "ProvisioningSucceeded");
        record(&self.registry, claim, PROVISIONER, kind, reason, &message);
        Ok(())
    }

    /// The directory for the volumes of a class.
    fn storage_directory(&self, class: &Value) -> Result<PathBuf, String> {
        let path = text(class, &["parameters", "path"]);
        if path.is_empty() {
            let result = fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.storage);
            return match result {
                Ok(()) => Ok(self.storage.clone()),
                Err(error) => Err(format!("cannot create {:?}: {error}", self.storage)),
            };
        }
        let path = PathBuf::from(path);
        let is_plain = |part| matches!(part, Component::RootDir | Component::Normal(_));
        if !path.is_absolute() || !path.components().all(is_plain) {
            return Err(format!("the path {path:?} must be absolute, without '..'"));
        }
        // A disk that is not mounted must not lead to volumes at the wrong place.
        if !path.is_dir() {
            return Err(format!("the directory {path:?} does not exist"));
        }
        // Without its disk, this directory would still exist.
        if is_mount_point(&path).map_err(|error| format!("cannot use {path:?}: {error}"))? {
            return Err(format!(
                "the path {path:?} is a mount point, use a directory inside of it"
            ));
        }
        Ok(path)
    }

    /// Remove the directory of a volume that nobody can use anymore, unless it should stay.
    fn remove_volume(&self, volume: &Value) -> Result<(), String> {
        // Removing other volumes takes time, in which somebody can have decided to keep this one.
        let scope = scope_of(&PERSISTENT_VOLUMES, volume);
        let volume = &match self.registry.get(&scope, name(volume)) {
            Ok(current) if uid(&current) == uid(volume) => current,
            Err(error) if error.code != 404 => return Err(error.message),
            _ => return Ok(()),
        };
        let finalizers = items(at(volume, &["metadata", "finalizers"]));
        let has = |finalizer: &str| finalizers.iter().any(|entry| entry == finalizer);
        if has(VOLUME_FINALIZER) || !has(FINALIZER) {
            return Ok(());
        }
        if text(volume, &["spec", "persistentVolumeReclaimPolicy"]) == "Delete" {
            let path = Path::new(text(volume, &["spec", "local", "path"]));
            self.remove_directory(name(volume), path)
                .map_err(|error| format!("cannot remove {path:?}: {error}"))?;
            info!("removed volume {}", name(volume));
        }
        let others: Vec<_> = finalizers
            .iter()
            .filter(|entry| *entry != FINALIZER)
            .collect();
        let version = &volume["metadata"]["resourceVersion"];
        let change = json!({"metadata": {"finalizers": others, "resourceVersion": version}});
        match patch(
            &self.registry,
            &PERSISTENT_VOLUMES,
            volume,
            Part::Main,
            change,
        ) {
            // A change in the meantime causes another pass.
            Err(error) if ![404, 409].contains(&error.code) => Err(error.message),
            _ => Ok(()),
        }
    }

    fn remove_directory(&self, volume_name: &str, path: &Path) -> io::Result<()> {
        // Users can create volumes that look like those of this module.
        let is_own = path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            name.strip_prefix(volume_name)
                .is_some_and(|rest| rest.starts_with('_'))
        });
        if !path.is_absolute() || !is_own {
            return Err(io::Error::other("this is not a directory from kubelik"));
        }
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(io::ErrorKind::NotADirectory.into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // If the parent is missing as well, its disk is probably not mounted.
                return match path.parent() {
                    Some(parent) if parent.is_dir() => Ok(()),
                    _ => Err(error),
                };
            }
            Err(error) => return Err(error),
        }
        match &self.namespace {
            Some(namespace) => namespace.remove(path, &[]),
            None => files::remove_tree(path),
        }
    }
}

fn is_mount_point(path: &Path) -> io::Result<bool> {
    let status = statx(CWD, path, AtFlags::empty(), StatxFlags::empty())?;
    Ok(status.stx_attributes.contains(StatxAttributes::MOUNT_ROOT))
}

/// Create the directory of a volume, which containers with any user can use.
fn create_directory(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        // An interrupted attempt created it.
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        result => result?,
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o777))?;
    files::sync(path.parent().unwrap_or(path))
}

/// Refuse what a directory cannot do.
fn check_support(claim: &Value, class: &Value) -> Result<(), String> {
    let spec = at(claim, &["spec"]);
    if spec["volumeMode"] == "Block" {
        return Err("this class has no volumes with the mode Block".to_owned());
    }
    for key in ["selector", "dataSource", "dataSourceRef"] {
        if !spec[key].is_null() {
            return Err(format!("claims for this class cannot have a {key}"));
        }
    }
    if !items(at(class, &["mountOptions"])).is_empty() {
        return Err("this class cannot have mountOptions".to_owned());
    }
    let parameters = at(class, &["parameters"]).as_object();
    let mut parameters = parameters.into_iter().flatten();
    match parameters.find(|(key, _)| *key != "path") {
        Some((key, _)) => Err(format!("the class has an unknown parameter {key:?}")),
        None => Ok(()),
    }
}

/// Whether a claim has this volume.
fn uses(claim: &Value, volume: &Value) -> bool {
    text(claim, &["status", "phase"]) == "Bound"
        && text(claim, &["spec", "volumeName"]) == name(volume)
        && text(volume, &["spec", "claimRef", "uid"]) == uid(claim)
}

/// Give a volume the size that its claim asks for. This only changes numbers.
fn expand(registry: &Registry, claim: &Value, volume: &Value) -> Result<(), ApiError> {
    let wanted = at(claim, &["spec", "resources", "requests", "storage"]);
    let is_smaller = |object: &Value, path: &[&str]| {
        quantity(at(object, path)).unwrap_or(0.0) < requested(claim)
    };
    if is_smaller(volume, &["spec", "capacity", "storage"]) {
        let change = json!({"spec": {"capacity": {"storage": wanted}}});
        patch(registry, &PERSISTENT_VOLUMES, volume, Part::Main, change)?;
    }
    if is_smaller(claim, &["status", "capacity", "storage"]) {
        let change = json!({"status": {"capacity": {"storage": wanted}}});
        patch(
            registry,
            &PERSISTENT_VOLUME_CLAIMS,
            claim,
            Part::Status,
            change,
        )?;
        let (kind, reason) = (EventKind::Normal, "FileSystemResizeSuccessful");
        let message = "The volume has the new size. kubelik does not enforce it.";
        record(registry, claim, PROVISIONER, kind, reason, message);
    }
    Ok(())
}

/// Show in the claims how much their files take, until something unexpected happens.
pub(super) async fn measure(node: Arc<Node>) -> Result<Infallible, Error> {
    // When each volume is measured next, and the time until the measurement after that.
    let mut plan: HashMap<String, (Instant, Duration)> = HashMap::new();
    loop {
        let (worker, mut present) = (node.clone(), std::mem::take(&mut plan));
        plan = blocking(move || {
            worker.measure(&mut present)?;
            Ok(present)
        })
        .await?;
        sleep(MEASURE_FIRST).await;
    }
}

impl Node {
    fn measure(&self, plan: &mut HashMap<String, (Instant, Duration)>) -> Result<(), ApiError> {
        let registry = &self.registry;
        let claims = list(registry, &PERSISTENT_VOLUME_CLAIMS)?;
        plan.retain(|uid, _| claims.iter().any(|claim| self::uid(claim) == uid));
        if claims.is_empty() {
            return Ok(());
        }
        let volumes = list(registry, &PERSISTENT_VOLUMES)?;
        for claim in &claims {
            let mut volumes = volumes.iter();
            let Some(volume) = volumes.find(|volume| is_own(volume) && uses(claim, volume)) else {
                continue;
            };
            let entry = plan
                .entry(uid(claim).to_owned())
                .or_insert((Instant::now(), MEASURE_FIRST));
            if entry.0 > Instant::now() {
                continue;
            }
            let path = Path::new(text(volume, &["spec", "local", "path"]));
            let result = match &self.namespace {
                Some(namespace) => namespace.disk_usage(path),
                None => tree::disk_usage(path),
            };
            *entry = (Instant::now() + entry.1, (entry.1 * 2).min(MEASURE_LAST));
            let used = match result {
                Ok(used) => used.bytes,
                Err(error) => {
                    warn!("cannot measure volume {}: {error}", name(volume));
                    continue;
                }
            };
            let result = show_usage(registry, claim, volume, used);
            // The claim can be gone or replaced by now.
            if let Err(error) = result
                && ![404, 409].contains(&error.code)
            {
                warn!(
                    "cannot show the size of volume {}: {}",
                    name(volume),
                    error.message
                );
            }
        }
        Ok(())
    }
}

#[expect(clippy::cast_precision_loss, reason = "the numbers are for people")]
fn show_usage(
    registry: &Registry,
    claim: &Value,
    volume: &Value,
    used: u64,
) -> Result<(), ApiError> {
    let shown = size_text(used);
    if annotation(claim, USED_ANNOTATION) != shown {
        let change = json!({"metadata": {"annotations": {USED_ANNOTATION: shown}}});
        patch(
            registry,
            &PERSISTENT_VOLUME_CLAIMS,
            claim,
            Part::Main,
            change,
        )?;
    }
    let capacity = quantity(at(volume, &["spec", "capacity", "storage"])).unwrap_or(0.0);
    if used as f64 > capacity {
        let message = format!(
            "The files take more than the {} that the volume should have. kubelik does not limit \
             them, but they can fill the disk.",
            quantity_text("storage", capacity)
        );
        let (kind, reason) = (EventKind::Warning, "VolumeOverCapacity");
        record_once(registry, claim, PROVISIONER, kind, reason, &message);
    }
    Ok(())
}

/// Write a size with two digits or more, so that small changes do not matter. It is never less than
/// the real one.
fn size_text(bytes: u64) -> String {
    let units = [("Ti", 40), ("Gi", 30), ("Mi", 20)];
    let unit = units.iter().find(|(_, bits)| bytes >> bits >= 10);
    let (unit, bits) = unit.unwrap_or(&("Ki", 10));
    format!("{}{unit}", bytes.div_ceil(1 << bits))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_short() {
        for (bytes, expected) in [
            (0, "0Ki"),
            (4096, "4Ki"),
            (10 << 20, "10Mi"),
            ((9 << 30) + 1, "9217Mi"),
            ((20 << 30) + 1, "21Gi"),
        ] {
            assert_eq!(size_text(bytes), expected);
        }
    }

    #[test]
    fn mount_points_are_recognized() {
        let directory = tempfile::tempdir().expect("create temp directory");
        assert!(!is_mount_point(directory.path()).expect("status"));
        assert!(is_mount_point(Path::new("/proc")).expect("status"));
    }

    #[test]
    fn unsupported_claims_are_refused() {
        let class = json!({"parameters": {"path": "/data"}});
        let claim = json!({"spec": {"volumeMode": "Filesystem"}});
        assert_eq!(check_support(&claim, &class), Ok(()));
        for (claim, class) in [
            (json!({"spec": {"volumeMode": "Block"}}), class.clone()),
            (json!({"spec": {"selector": {}}}), class.clone()),
            (json!({"spec": {"dataSource": {"name": "a"}}}), class),
            (claim.clone(), json!({"parameters": {"size": "1"}})),
            (claim, json!({"mountOptions": ["ro"]})),
        ] {
            assert!(check_support(&claim, &class).is_err(), "{claim} {class}");
        }
    }
}
