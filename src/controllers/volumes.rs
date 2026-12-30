//! Connects PersistentVolumeClaims with PersistentVolumes, and keeps both while they are used.
//!
//! The volumes themselves come from users or from provisioners. A provisioner acts on claims with the
//! annotation that names it. kubelik has one for directories of the node, which is part of the agent.

use serde_json::{Value, json};

use super::pods::is_finished;
use super::recorder::record_once;
use super::scheduler::matches_node_selector;
use super::{EventKind, Pass, namespace, scope_of, uid};
use crate::api::document::{at, is_deleting, items, name, text};
use crate::api::storage::{
    CLAIM_FINALIZER, VOLUME_FINALIZER, default_class, requested, wants_default_class,
};
use crate::api::{
    ApiError, FieldValidation, PERSISTENT_VOLUME_CLAIMS, PERSISTENT_VOLUMES, PODS, Part,
    STORAGE_CLASSES, matches_labels, quantity,
};

const COMPONENT: &str = "persistentvolume-controller";
/// The node for whose Pod a volume is needed.
pub(crate) const NODE_ANNOTATION: &str = "volume.kubernetes.io/selected-node";
/// Asks a provisioner for a volume.
pub(crate) const PROVISIONER_ANNOTATION: &str = "volume.kubernetes.io/storage-provisioner";
/// The older name, which some provisioners still expect.
const BETA_PROVISIONER_ANNOTATION: &str = "volume.beta.kubernetes.io/storage-provisioner";
/// Marks volumes from a provisioner.
pub(crate) const PROVISIONED_ANNOTATION: &str = "pv.kubernetes.io/provisioned-by";
/// Marks claims that had a volume. If it disappears, it is not replaced by an empty one.
const COMPLETED_ANNOTATION: &str = "pv.kubernetes.io/bind-completed";
/// Marks what the controller decided, and not a user.
const CONTROLLER_ANNOTATION: &str = "pv.kubernetes.io/bound-by-controller";
/// A class with this provisioner only has volumes that users create.
const NO_PROVISIONER: &str = "kubernetes.io/no-provisioner";

/// The agent, which cannot be missing, provides volumes for these.
const OWN_PROVISIONERS: &str = "kubelik.dev/";

/// Everything about storage in the cluster.
pub(super) struct Storage {
    pub(super) claims: Vec<Value>,
    pub(super) volumes: Vec<Value>,
    pub(super) classes: Vec<Value>,
}

impl Storage {
    pub(super) fn load(pass: &Pass) -> Result<Self, ApiError> {
        Ok(Self {
            claims: pass.list(&PERSISTENT_VOLUME_CLAIMS)?,
            volumes: pass.list(&PERSISTENT_VOLUMES)?,
            classes: pass.list(&STORAGE_CLASSES)?,
        })
    }

    pub(super) fn claim(&self, namespace: &str, name: &str) -> Option<&Value> {
        let mut claims = self.claims.iter();
        claims.find(|claim| super::namespace(claim) == namespace && self::name(claim) == name)
    }

    pub(super) fn volume(&self, name: &str) -> Option<&Value> {
        self.volumes
            .iter()
            .find(|volume| self::name(volume) == name)
    }

    pub(super) fn class_of(&self, claim: &Value) -> Option<&Value> {
        let name = text(claim, &["spec", "storageClassName"]);
        self.classes.iter().find(|class| self::name(class) == name)
    }

    /// Whether a claim gets its volume only when a Pod needs it.
    pub(super) fn is_delayed(&self, claim: &Value) -> bool {
        self.class_of(claim)
            .is_some_and(|class| class["volumeBindingMode"] == "WaitForFirstConsumer")
    }

    /// The volume that suits a claim best. `node` restricts the choice to volumes that this node can
    /// use. This does not apply to a volume that somebody reserved for the claim: Pods that wait for
    /// the claim then go to a node that can use the volume.
    pub(super) fn matching(&self, claim: &Value, node: Option<&Value>) -> Option<&Value> {
        let reserved = self.reserved(claim);
        if reserved.is_some() {
            return reserved;
        }
        let selector = at(claim, &["spec", "selector"]);
        let fits = |volume: &&Value| {
            !is_deleting(volume)
                && at(volume, &["spec", "claimRef"]).is_null()
                && mismatch(claim, volume).is_none()
                && (selector.is_null()
                    || matches_labels(selector, at(volume, &["metadata", "labels"]))
                        .unwrap_or(false))
                && node.is_none_or(|node| is_reachable(volume, node))
        };
        // The smallest one wastes the least space.
        let volumes = self.volumes.iter().filter(fits);
        volumes.min_by(|a, b| {
            let sizes = capacity(a).total_cmp(&capacity(b));
            sizes.then_with(|| name(a).cmp(name(b)))
        })
    }

    /// A volume that was already set aside for a claim.
    pub(super) fn reserved(&self, claim: &Value) -> Option<&Value> {
        let own = |volume: &&Value| {
            !is_deleting(volume)
                && refers_to(volume, claim)
                && capacity(volume) >= requested(claim)
                && at(volume, &["spec", "volumeMode"]) == at(claim, &["spec", "volumeMode"])
        };
        let mut volumes: Vec<_> = self.volumes.iter().filter(own).collect();
        // Volumes for exactly this claim, and not only for its name, come first.
        volumes.sort_by_key(|volume| text(volume, &["spec", "claimRef", "uid"]).is_empty());
        volumes.first().copied()
    }

    /// Whether a volume for the claim can appear on demand.
    pub(super) fn can_provision(&self, claim: &Value) -> bool {
        self.class_of(claim)
            .is_some_and(|class| class["provisioner"] != NO_PROVISIONER)
    }

    fn replace(&mut self, volume: Value) {
        let mut volumes = self.volumes.iter_mut();
        if let Some(old) = volumes.find(|old| uid(old) == uid(&volume)) {
            *old = volume;
        }
    }
}

fn capacity(volume: &Value) -> f64 {
    quantity(at(volume, &["spec", "capacity", "storage"])).unwrap_or(0.0)
}

/// Whether a volume is reserved for a claim, which may have been done before the claim existed.
fn refers_to(volume: &Value, claim: &Value) -> bool {
    let reference = at(volume, &["spec", "claimRef"]);
    let reserved = text(reference, &["uid"]);
    text(reference, &["name"]) == name(claim)
        && text(reference, &["namespace"]) == namespace(claim)
        && (reserved.is_empty() || reserved == uid(claim))
}

/// Why a volume does not do what a claim asks for.
fn mismatch(claim: &Value, volume: &Value) -> Option<&'static str> {
    let field = |object, key| text(object, &["spec", key]).to_owned();
    let same = |key| field(claim, key) == field(volume, key);
    let offered = items(at(volume, &["spec", "accessModes"]));
    let mut wanted = items(at(claim, &["spec", "accessModes"])).iter();
    if capacity(volume) < requested(claim) {
        Some("requested PV is too small")
    } else if !same("storageClassName") {
        Some("storageClassName does not match")
    } else if !same("volumeAttributesClassName") {
        Some("volumeAttributesClassName does not match")
    } else if !same("volumeMode") {
        Some("incompatible volumeMode")
    } else if !wanted.all(|mode| offered.contains(mode)) {
        Some("incompatible accessMode")
    } else {
        None
    }
}

/// Whether Pods on a node can use a volume.
pub(super) fn is_reachable(volume: &Value, node: &Value) -> bool {
    let required = at(volume, &["spec", "nodeAffinity", "required"]);
    required.is_null() || matches_node_selector(required, node)
}

/// The names of the claims behind the volumes of a Pod, and whether each one belongs to the Pod.
pub(crate) fn claims_of(pod: &Value) -> impl Iterator<Item = (String, bool)> {
    items(at(pod, &["spec", "volumes"]))
        .iter()
        .filter_map(|volume| {
            if !at(volume, &["ephemeral"]).is_null() {
                let name = format!("{}-{}", name(pod), text(volume, &["name"]));
                return Some((name, true));
            }
            let name = text(volume, &["persistentVolumeClaim", "claimName"]);
            (!name.is_empty()).then(|| (name.to_owned(), false))
        })
}

/// Whether a claim was made for a volume of this Pod.
pub(crate) fn is_owned_by(claim: &Value, pod: &Value) -> bool {
    items(at(claim, &["metadata", "ownerReferences"]))
        .iter()
        .any(|owner| owner["uid"] == uid(pod))
}

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    let pods = pass.list(&PODS)?;
    for pod in pods.iter().filter(|pod| !is_deleting(pod)) {
        let result = create_ephemeral(pass, pod);
        pass.check(pod, result);
    }
    let mut storage = Storage::load(pass)?;
    if storage.claims.is_empty() && storage.volumes.is_empty() {
        return Ok(());
    }
    for index in 0..storage.claims.len() {
        let claim = storage.claims[index].clone();
        let result = if is_deleting(&claim) {
            release_claim(pass, &claim, &pods)
        } else {
            sync_claim(pass, &claim, &mut storage, &pods)
        };
        pass.check(&claim, result);
    }
    for volume in &storage.volumes {
        let result = sync_volume(pass, volume);
        pass.check(volume, result);
    }
    Ok(())
}

/// Create the claims that live as long as a Pod.
fn create_ephemeral(pass: &Pass, pod: &Value) -> Result<(), ApiError> {
    if is_finished(pod) {
        return Ok(());
    }
    for volume in items(at(pod, &["spec", "volumes"])) {
        let template = at(volume, &["ephemeral", "volumeClaimTemplate"]);
        if template.is_null() {
            continue;
        }
        let claim_name = format!("{}-{}", name(pod), text(volume, &["name"]));
        let scope = scope_of(&PERSISTENT_VOLUME_CLAIMS, pod);
        match pass.registry.get(&scope, &claim_name) {
            Ok(_) => continue,
            Err(error) if error.code == 404 => {}
            Err(error) => return Err(error),
        }
        let claim = json!({
            "metadata": {
                "name": claim_name,
                "labels": template["metadata"]["labels"],
                "annotations": template["metadata"]["annotations"],
                "ownerReferences": [super::owner_reference(pod)],
            },
            "spec": template["spec"],
        });
        let created = pass.registry.create(&scope, claim, FieldValidation::Ignore);
        if let Err(error) = created {
            let message = format!(
                "ephemeral volume {}: create PVC {claim_name}: {}",
                text(volume, &["name"]),
                error.message
            );
            warn(pass, pod, "ProvisioningFailed", &message);
            return Err(error);
        }
    }
    Ok(())
}

fn warn(pass: &Pass, object: &Value, reason: &str, message: &str) {
    let kind = EventKind::Warning;
    record_once(pass.registry, object, COMPONENT, kind, reason, message);
}

fn inform(pass: &Pass, object: &Value, reason: &str, message: &str) {
    let kind = EventKind::Normal;
    record_once(pass.registry, object, COMPONENT, kind, reason, message);
}

/// Let a deleted claim go when no Pod uses its files.
fn release_claim(pass: &Pass, claim: &Value, pods: &[Value]) -> Result<(), ApiError> {
    let is_used = pods.iter().any(|pod| {
        // Pods without a node cannot start with this claim anymore.
        namespace(pod) == namespace(claim)
            && !text(pod, &["spec", "nodeName"]).is_empty()
            && !is_finished(pod)
            && claims_of(pod).any(|(used, _)| used == name(claim))
    });
    if is_used {
        return Ok(());
    }
    remove_finalizer(pass, &PERSISTENT_VOLUME_CLAIMS, claim, CLAIM_FINALIZER)
}

fn remove_finalizer(
    pass: &Pass,
    resource: &'static crate::api::Resource,
    object: &Value,
    finalizer: &str,
) -> Result<(), ApiError> {
    let finalizers = items(at(object, &["metadata", "finalizers"]));
    if !finalizers.iter().any(|entry| entry == finalizer) {
        return Ok(());
    }
    let others: Vec<_> = finalizers
        .iter()
        .filter(|entry| *entry != finalizer)
        .collect();
    let version = &object["metadata"]["resourceVersion"];
    let patch = json!({"metadata": {"finalizers": others, "resourceVersion": version}});
    pass.patch(resource, object, Part::Main, patch)?;
    Ok(())
}

fn annotation<'a>(object: &'a Value, key: &str) -> &'a str {
    text(object, &["metadata", "annotations", key])
}

fn sync_claim(
    pass: &Pass,
    claim: &Value,
    storage: &mut Storage,
    pods: &[Value],
) -> Result<(), ApiError> {
    if text(claim, &["spec", "volumeName"]).is_empty() {
        find_volume(pass, claim, storage, pods)
    } else {
        keep_volume(pass, claim, storage)
    }
}

/// Look after a claim whose volume is decided.
fn keep_volume(pass: &Pass, claim: &Value, storage: &mut Storage) -> Result<(), ApiError> {
    let volume_name = text(claim, &["spec", "volumeName"]);
    let was_bound = !annotation(claim, COMPLETED_ANNOTATION).is_empty();
    let Some(volume) = storage.volume(volume_name) else {
        if was_bound {
            let message = "Bound claim has lost its PersistentVolume. Data on the volume is lost!";
            return lose(pass, claim, "ClaimLost", message);
        }
        // The user can create the volume later.
        return set_phase(pass, claim, "Pending");
    };
    let is_free = at(volume, &["spec", "claimRef"]).is_null();
    if !is_free && !refers_to(volume, claim) {
        if was_bound {
            let message = "Two claims are bound to the same volume, this one is bound incorrectly";
            return lose(pass, claim, "ClaimMisbound", message);
        }
        let message = format!("volume {volume_name:?} already bound to a different claim.");
        warn(pass, claim, "FailedBinding", &message);
        return set_phase(pass, claim, "Pending");
    }
    if is_free
        && !was_bound
        && let Some(problem) = mismatch(claim, volume)
    {
        let message = format!("Cannot bind to requested volume {volume_name:?}: {problem}");
        warn(pass, claim, "VolumeMismatch", &message);
        return set_phase(pass, claim, "Pending");
    }
    let volume = volume.clone();
    bind(pass, claim, &volume, storage)
}

fn set_phase(pass: &Pass, claim: &Value, phase: &str) -> Result<(), ApiError> {
    if text(claim, &["status", "phase"]) != phase {
        let patch = json!({"status": {"phase": phase}});
        pass.patch(&PERSISTENT_VOLUME_CLAIMS, claim, Part::Status, patch)?;
    }
    Ok(())
}

fn lose(pass: &Pass, claim: &Value, reason: &str, message: &str) -> Result<(), ApiError> {
    if text(claim, &["status", "phase"]) == "Lost" {
        return Ok(());
    }
    warn(pass, claim, reason, message);
    let status = json!({"phase": "Lost", "accessModes": null, "capacity": null});
    let patch = json!({"status": status});
    pass.patch(&PERSISTENT_VOLUME_CLAIMS, claim, Part::Status, patch)?;
    Ok(())
}

/// Write down on both sides that a claim and a volume belong together. Does nothing if they already
/// do.
fn bind(pass: &Pass, claim: &Value, volume: &Value, storage: &mut Storage) -> Result<(), ApiError> {
    let mut volume = volume.clone();
    if text(&volume, &["spec", "claimRef", "uid"]) != uid(claim) {
        let mut patch = json!({
            "metadata": {"resourceVersion": volume["metadata"]["resourceVersion"]},
            "spec": {"claimRef": {
                "apiVersion": "v1",
                "kind": "PersistentVolumeClaim",
                "namespace": namespace(claim),
                "name": name(claim),
                "uid": uid(claim),
                "resourceVersion": claim["metadata"]["resourceVersion"],
            }},
        });
        if at(&volume, &["spec", "claimRef"]).is_null() {
            patch["metadata"]["annotations"] = json!({CONTROLLER_ANNOTATION: "yes"});
        }
        volume = pass.patch(&PERSISTENT_VOLUMES, &volume, Part::Main, patch)?;
    }
    if text(&volume, &["status", "phase"]) != "Bound" {
        let patch = json!({"status": {"phase": "Bound", "reason": null, "message": null}});
        volume = pass.patch(&PERSISTENT_VOLUMES, &volume, Part::Status, patch)?;
    }
    let is_chosen = !text(claim, &["spec", "volumeName"]).is_empty();
    if !is_chosen || annotation(claim, COMPLETED_ANNOTATION).is_empty() {
        let mut annotations = json!({COMPLETED_ANNOTATION: "yes"});
        if !is_chosen {
            annotations[CONTROLLER_ANNOTATION] = "yes".into();
        }
        let patch = json!({
            "metadata": {"annotations": annotations},
            "spec": {"volumeName": name(&volume)},
        });
        pass.patch(&PERSISTENT_VOLUME_CLAIMS, claim, Part::Main, patch)?;
    }
    if text(claim, &["status", "phase"]) != "Bound" {
        let status = json!({
            "phase": "Bound",
            "accessModes": volume["spec"]["accessModes"],
            "capacity": volume["spec"]["capacity"],
        });
        let patch = json!({"status": status});
        pass.patch(&PERSISTENT_VOLUME_CLAIMS, claim, Part::Status, patch)?;
    }
    storage.replace(volume);
    Ok(())
}

/// Find a volume for a claim, or ask a provisioner for one.
fn find_volume(
    pass: &Pass,
    claim: &Value,
    storage: &mut Storage,
    pods: &[Value],
) -> Result<(), ApiError> {
    if wants_default_class(claim)
        && let Some(class) = default_class(&storage.classes)
    {
        // There was no default when the claim was created. The change causes another pass.
        let patch = json!({"spec": {"storageClassName": class}});
        pass.patch(&PERSISTENT_VOLUME_CLAIMS, claim, Part::Main, patch)?;
        return Ok(());
    }
    set_phase(pass, claim, "Pending")?;

    let node_name = annotation(claim, NODE_ANNOTATION);
    if storage.is_delayed(claim) && node_name.is_empty() {
        if let Some(volume) = storage.reserved(claim).cloned() {
            return bind(pass, claim, &volume, storage);
        }
        // The scheduler does this for other Pods.
        let user = pods.iter().find(|pod| {
            namespace(pod) == namespace(claim)
                && !text(pod, &["spec", "nodeName"]).is_empty()
                && !is_finished(pod)
                && !is_deleting(pod)
                && claims_of(pod).any(|(used, _)| used == name(claim))
        });
        if let Some(pod) = user {
            return select_node(pass, claim, text(pod, &["spec", "nodeName"]));
        }
        let message = "waiting for first consumer to be created before binding";
        inform(pass, claim, "WaitForFirstConsumer", message);
        return Ok(());
    }

    let nodes = if node_name.is_empty() {
        Vec::new()
    } else {
        pass.list(&crate::api::NODES)?
    };
    let node = nodes.iter().find(|node| name(node) == node_name);
    if node.is_none() && storage.is_delayed(claim) && storage.reserved(claim).is_none() {
        // Any volume could be out of reach for the Pod. The scheduler chooses another node.
        let message = format!("waiting for another node, because {node_name:?} does not exist");
        inform(pass, claim, "WaitForFirstConsumer", &message);
        return Ok(());
    }
    if let Some(volume) = storage.matching(claim, node).cloned() {
        return bind(pass, claim, &volume, storage);
    }

    let class_name = text(claim, &["spec", "storageClassName"]);
    let Some(class) = storage.class_of(claim) else {
        if class_name.is_empty() {
            let message = "no persistent volumes available for this claim and no storage class is \
                           set";
            inform(pass, claim, "FailedBinding", message);
        } else {
            let message = format!("storageclass.storage.k8s.io {class_name:?} not found");
            warn(pass, claim, "ProvisioningFailed", &message);
        }
        return Ok(());
    };
    if !storage.can_provision(claim) {
        let message = format!(
            "no persistent volumes available for this claim, and storage class {class_name:?} does \
             not create any"
        );
        inform(pass, claim, "FailedBinding", &message);
        return Ok(());
    }
    let provisioner = text(class, &["provisioner"]);
    if annotation(claim, PROVISIONER_ANNOTATION) != provisioner {
        let patch = json!({"metadata": {"annotations": {
            PROVISIONER_ANNOTATION: provisioner,
            BETA_PROVISIONER_ANNOTATION: provisioner,
        }}});
        pass.patch(&PERSISTENT_VOLUME_CLAIMS, claim, Part::Main, patch)?;
    }
    if provisioner.starts_with(OWN_PROVISIONERS) {
        return Ok(());
    }
    let message = format!(
        "Waiting for a volume to be created either by the external provisioner '{provisioner}' or \
         manually by the system administrator. If volume creation is delayed, please verify that \
         the provisioner is running and correctly registered."
    );
    inform(pass, claim, "ExternalProvisioning", &message);
    Ok(())
}

/// Write down where a delayed claim needs its volume.
pub(super) fn select_node(pass: &Pass, claim: &Value, node: &str) -> Result<(), ApiError> {
    if annotation(claim, NODE_ANNOTATION) != node {
        let patch = json!({"metadata": {"annotations": {NODE_ANNOTATION: node}}});
        pass.patch(&PERSISTENT_VOLUME_CLAIMS, claim, Part::Main, patch)?;
    }
    Ok(())
}

/// Update the phase of a volume.
fn sync_volume(pass: &Pass, volume: &Value) -> Result<(), ApiError> {
    let reference = at(volume, &["spec", "claimRef"]);
    let claim_uid = text(reference, &["uid"]);
    let mut problem = "";
    let phase = if claim_uid.is_empty() {
        "Available"
    } else {
        // This has to use the latest state: the claim can be newer than the list.
        let scope = crate::api::Scope {
            resource: &PERSISTENT_VOLUME_CLAIMS,
            namespace: Some(text(reference, &["namespace"]).to_owned()),
        };
        let claim = match pass.registry.get(&scope, text(reference, &["name"])) {
            Ok(claim) => Some(claim).filter(|claim| uid(claim) == claim_uid),
            Err(error) if error.code == 404 => None,
            Err(error) => return Err(error),
        };
        let chosen = claim.as_ref().map(|claim| {
            let chosen = text(claim, &["spec", "volumeName"]);
            chosen.is_empty() || chosen == name(volume)
        });
        match chosen {
            Some(true) => "Bound",
            Some(false) if !annotation(volume, CONTROLLER_ANNOTATION).is_empty() => {
                // The claim got another volume, and nobody ever used this one.
                let version = &volume["metadata"]["resourceVersion"];
                let patch = json!({
                    "metadata": {
                        "annotations": {CONTROLLER_ANNOTATION: null},
                        "resourceVersion": version,
                    },
                    "spec": {"claimRef": null},
                });
                pass.patch(&PERSISTENT_VOLUMES, volume, Part::Main, patch)?;
                return Ok(());
            }
            _ => {
                let policy = text(volume, &["spec", "persistentVolumeReclaimPolicy"]);
                let is_provisioned = !annotation(volume, PROVISIONED_ANNOTATION).is_empty();
                problem = match policy {
                    "Recycle" => "the reclaim policy Recycle is not supported",
                    "Delete" if !is_provisioned => {
                        "only volumes from a provisioner can be deleted with their claim"
                    }
                    _ => "",
                };
                if problem.is_empty() {
                    "Released"
                } else {
                    "Failed"
                }
            }
        }
    };
    if text(volume, &["status", "phase"]) != phase
        || text(volume, &["status", "message"]) != problem
    {
        if !problem.is_empty() {
            warn(pass, volume, "VolumeFailedReclaim", problem);
        }
        let message = (!problem.is_empty()).then_some(problem);
        let patch = json!({"status": {"phase": phase, "message": message, "reason": null}});
        pass.patch(&PERSISTENT_VOLUMES, volume, Part::Status, patch)?;
        // The change causes another pass, which looks at the finalizer.
        return Ok(());
    }
    if is_deleting(volume) && phase != "Bound" {
        return remove_finalizer(pass, &PERSISTENT_VOLUMES, volume, VOLUME_FINALIZER);
    }
    Ok(())
}
