//! Keeps numbered Pods for each StatefulSet, and starts, stops, and replaces them in order.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::pods::{self, BATCH, is_finished};
use super::revisions::{self, HASH_LABEL, has_version};
use super::{
    EventKind, Pass, is_available, is_ready, namespace, number, owner_reference, record, scope_of,
    uid,
};
use crate::api::document::{at, is_deleting, items, name, text};
use crate::api::{
    ApiError, CONTROLLER_REVISIONS, FieldValidation, PERSISTENT_VOLUME_CLAIMS, PODS, Part,
    STATEFUL_SETS, share, with_claims,
};

const COMPONENT: &str = "statefulset-controller";

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    let sets = pass.list(&STATEFUL_SETS)?;
    if sets.is_empty() {
        return Ok(());
    }
    let all_revisions = pass.list(&CONTROLLER_REVISIONS)?;
    let all_pods = pass.list(&PODS)?;
    let has_claims = |set: &Value| !templates(set).is_empty();
    let all_claims = if sets.iter().any(has_claims) {
        pass.list(&PERSISTENT_VOLUME_CLAIMS)?
    } else {
        Vec::new()
    };
    for set in sets.iter().filter(|set| !is_deleting(set)) {
        let result = reconcile_one(pass, set, &all_revisions, &all_pods, &all_claims);
        pass.check(set, result);
    }
    Ok(())
}

/// The claims that every Pod of a StatefulSet gets.
fn templates(set: &Value) -> &[Value] {
    items(at(set, &["spec", "volumeClaimTemplates"]))
}

/// The number at the end of the name of a Pod.
fn ordinal(set: &Value, pod: &Value) -> Option<i64> {
    let digits = name(pod).strip_prefix(name(set))?.strip_prefix('-')?;
    // Names such as `web-01` do not belong to a StatefulSet.
    let ordinal: i64 = digits.parse().ok()?;
    (ordinal >= 0 && ordinal.to_string() == digits).then_some(ordinal)
}

fn reconcile_one(
    pass: &mut Pass,
    set: &Value,
    all_revisions: &[Value],
    all_pods: &[Value],
    all_claims: &[Value],
) -> Result<(), ApiError> {
    let own = pods::claim(pass, set, all_pods, |pod| ordinal(set, pod).is_some())?;
    let mut own_revisions = revisions::claim(pass, set, all_revisions)?;
    let update = revisions::update(pass, &STATEFUL_SETS, set, &mut own_revisions)?;
    let current_name = text(set, &["status", "currentRevision"]);
    let current = own_revisions
        .iter()
        .find(|revision| name(revision) == current_name);
    let current = current.unwrap_or(&update).clone();

    let own = own.into_iter();
    let mut own: BTreeMap<_, _> = own
        .filter_map(|pod| Some((ordinal(set, pod)?, pod)))
        .collect();
    let first = number(set, &["spec", "ordinals", "start"]);
    let end = first + number(set, &["spec", "replicas"]);
    let mut surplus = own.split_off(&end);
    let inside = own.split_off(&first);
    surplus.append(&mut own);

    let min_ready = number(set, &["spec", "minReadySeconds"]);
    let mut available = Vec::new();
    for (ordinal, pod) in &inside {
        if is_available(pass, pod, min_ready) && pods::is_active(pod) {
            available.push(*ordinal);
        }
    }
    let state = State {
        set,
        first,
        end,
        inside,
        surplus,
        available,
        claims: all_claims,
        current,
        update,
    };
    let result = state.keep_claims(pass).and_then(|()| state.act(pass));
    state.report(pass)?;
    result?;
    let is_used = |revision: &Value| {
        let version = name(revision);
        [&state.current, &state.update]
            .iter()
            .any(|used| name(used) == version)
            || state.pods().any(|pod| has_version(pod, version))
    };
    revisions::remove_old(pass, set, &own_revisions, is_used)
}

struct State<'a> {
    set: &'a Value,
    /// The range of wanted ordinals.
    first: i64,
    end: i64,
    /// Pods with a wanted ordinal, and all others.
    inside: BTreeMap<i64, &'a Value>,
    surplus: BTreeMap<i64, &'a Value>,
    /// The ordinals of wanted Pods that are available.
    available: Vec<i64>,
    /// All claims at the start of the pass.
    claims: &'a [Value],
    /// The version before the present rollout, and the one that it leads to.
    current: Value,
    update: Value,
}

impl State<'_> {
    fn pods(&self) -> impl Iterator<Item = &Value> {
        self.inside.values().chain(self.surplus.values()).copied()
    }

    fn is_rolling(&self) -> bool {
        at(self.set, &["spec", "updateStrategy", "type"]) == "RollingUpdate"
    }

    /// Pods below this ordinal keep the current version.
    fn partition(&self) -> i64 {
        let path = ["spec", "updateStrategy", "rollingUpdate", "partition"];
        self.first + number(self.set, &path)
    }

    /// The version for a new Pod. A Pod that is lost during a rollout gets the version it had, unless
    /// it is its turn.
    fn version(&self, ordinal: i64) -> &Value {
        let is_updated = |pod: &&Value| has_version(pod, name(&self.update));
        let mut later = self.inside.range(ordinal + 1..);
        let is_old = self.is_rolling()
            && (ordinal < self.partition() || !later.all(|(_, pod)| is_updated(pod)));
        if is_old { &self.current } else { &self.update }
    }

    /// Take the next steps. With the policy `OrderedReady`, there is one at a time.
    fn act(&self, pass: &Pass) -> Result<(), ApiError> {
        let is_ordered = at(self.set, &["spec", "podManagementPolicy"]) != "Parallel";
        let mut is_waiting = false;
        let mut created = 0;
        for ordinal in self.first..self.end {
            match self.inside.get(&ordinal) {
                None if created < BATCH => {
                    self.create_claims(pass, ordinal)?;
                    let pod = self.new_pod(ordinal);
                    pods::create(pass, self.set, COMPONENT, pod)?;
                    created += 1;
                    is_waiting = true;
                }
                Some(pod) if !is_deleting(pod) && (is_finished(pod) || self.is_leftover(pod)) => {
                    pods::delete(pass, self.set, COMPONENT, pod)?;
                    is_waiting = true;
                }
                pod => {
                    // A claim can disappear before the Pod starts.
                    if pod.is_some_and(|pod| text(pod, &["spec", "nodeName"]).is_empty()) {
                        self.create_claims(pass, ordinal)?;
                    }
                    is_waiting |= !self.available.contains(&ordinal);
                }
            }
            if is_waiting && is_ordered {
                return Ok(());
            }
        }

        // As in upstream, only the first Pod that does not work can go before it works again.
        let first_broken = self.pods().find(|pod| is_deleting(pod) || !is_ready(pod));
        for pod in self.surplus.values().rev() {
            let is_blocked =
                !is_ready(pod) && first_broken.is_some_and(|first| uid(first) != uid(pod));
            if !is_deleting(pod) && !(is_ordered && is_blocked) {
                pods::delete(pass, self.set, COMPONENT, pod)?;
            }
            if is_ordered {
                return Ok(());
            }
        }
        if self.is_rolling() {
            self.roll(pass)?;
        }
        Ok(())
    }

    /// Whether a Pod does not work and comes from a rollout that was replaced by another one.
    /// Waiting for it would block the new rollout forever.
    fn is_leftover(&self, pod: &Value) -> bool {
        let is_known = [&self.current, &self.update]
            .iter()
            .any(|revision| has_version(pod, name(revision)));
        self.is_rolling() && !is_known && !is_ready(pod)
    }

    /// Replace Pods from the last to the first, while enough others are available.
    fn roll(&self, pass: &Pass) -> Result<(), ApiError> {
        let path = ["spec", "updateStrategy", "rollingUpdate", "maxUnavailable"];
        let limit = share(at(self.set, &path), self.end - self.first, true);
        let limit = usize::try_from(limit.unwrap_or(1).max(1)).unwrap_or(1);
        let wanted = usize::try_from(self.end - self.first).unwrap_or(0);
        let mut unavailable = wanted.saturating_sub(self.available.len());
        for (ordinal, pod) in self.inside.range(self.partition()..).rev() {
            if has_version(pod, name(&self.update)) || is_deleting(pod) {
                continue;
            }
            if self.available.contains(ordinal) {
                if unavailable >= limit {
                    return Ok(());
                }
                unavailable += 1;
            }
            pods::delete(pass, self.set, COMPONENT, pod)?;
        }
        Ok(())
    }

    fn claim_name(&self, template: &Value, ordinal: i64) -> String {
        let template = text(template, &["metadata", "name"]);
        format!("{template}-{}-{ordinal}", name(self.set))
    }

    fn claim(&self, claim_name: &str) -> Option<&Value> {
        let is_own =
            |claim: &&Value| namespace(claim) == namespace(self.set) && name(claim) == claim_name;
        self.claims.iter().find(is_own)
    }

    /// Create the claims of a Pod that do not exist. Others keep their data.
    fn create_claims(&self, pass: &Pass, ordinal: i64) -> Result<(), ApiError> {
        for template in templates(self.set) {
            let claim_name = self.claim_name(template, ordinal);
            if self.claim(&claim_name).is_some() {
                continue;
            }
            let mut labels = at(template, &["metadata", "labels"]).clone();
            if labels.is_null() {
                labels = json!({});
            }
            let selected = at(self.set, &["spec", "selector", "matchLabels"]).as_object();
            for (key, value) in selected.into_iter().flatten() {
                labels[key] = value.clone();
            }
            let owners = self.claim_owners(&[], ordinal);
            let claim = json!({
                "metadata": {
                    "name": claim_name,
                    "labels": labels,
                    "annotations": template["metadata"]["annotations"],
                    "ownerReferences": (!owners.is_empty()).then_some(owners),
                },
                "spec": template["spec"],
            });
            let scope = scope_of(&PERSISTENT_VOLUME_CLAIMS, self.set);
            let result = pass.registry.create(&scope, claim, FieldValidation::Ignore);
            let start = format!(
                "create Claim {claim_name} Pod {}-{ordinal} in StatefulSet {}",
                name(self.set),
                name(self.set)
            );
            let (kind, reason, message) = match &result {
                Ok(_) => (
                    EventKind::Normal,
                    "SuccessfulCreate",
                    format!("{start} success"),
                ),
                Err(error) if error.reason == "AlreadyExists" => continue,
                Err(error) => (
                    EventKind::Warning,
                    "FailedCreate",
                    format!("{start} failed error: {}", error.message),
                ),
            };
            record(pass.registry, self.set, COMPONENT, kind, reason, &message);
            result?;
        }
        Ok(())
    }

    /// Who a claim belongs to. It is deleted with its last owner, and never without one.
    fn claim_owners(&self, others: &[Value], ordinal: i64) -> Vec<Value> {
        let policy = |key: &str| {
            let path = ["spec", "persistentVolumeClaimRetentionPolicy", key];
            at(self.set, &path) == "Delete"
        };
        let pod_name = format!("{}-{ordinal}", name(self.set));
        let is_own = |owner: &&Value| {
            owner["uid"] == uid(self.set) || owner["kind"] == "Pod" && owner["name"] == pod_name
        };
        let mut owners: Vec<_> = others
            .iter()
            .filter(|owner| !is_own(owner))
            .cloned()
            .collect();
        // Somebody else decides about this claim.
        if owners.iter().any(|owner| owner["controller"] == true) {
            return owners;
        }
        if let Some(pod) = self.surplus.get(&ordinal)
            && policy("whenScaled")
        {
            owners.push(owner_reference(pod));
        } else if policy("whenDeleted") {
            owners.push(owner_reference(self.set));
        }
        owners
    }

    /// Update the owners of the claims, before a Pod or the StatefulSet disappears.
    fn keep_claims(&self, pass: &Pass) -> Result<(), ApiError> {
        for template in templates(self.set) {
            for ordinal in self.inside.keys().chain(self.surplus.keys()) {
                let claim_name = self.claim_name(template, *ordinal);
                let Some(claim) = self.claim(&claim_name) else {
                    continue;
                };
                let present = items(at(claim, &["metadata", "ownerReferences"]));
                let wanted = self.claim_owners(present, *ordinal);
                if present != wanted {
                    let patch = json!({"metadata": {"ownerReferences": wanted}});
                    pass.patch(&PERSISTENT_VOLUME_CLAIMS, claim, Part::Main, patch)?;
                }
            }
        }
        Ok(())
    }

    fn new_pod(&self, ordinal: i64) -> Value {
        let revision = self.version(ordinal);
        let mut source = self.set.clone();
        source["spec"]["template"] = revisions::template(revision);
        let mut pod = pods::from_template(&source);
        let pod_name = format!("{}-{ordinal}", name(self.set));
        let metadata = &mut pod["metadata"];
        metadata["name"] = pod_name.as_str().into();
        metadata["labels"][HASH_LABEL] = name(revision).into();
        metadata["labels"]["apps.kubernetes.io/pod-index"] = ordinal.to_string().into();
        metadata["labels"]["statefulset.kubernetes.io/pod-name"] = pod_name.as_str().into();
        pod["spec"] = with_claims(&self.set["spec"], &pod["spec"], &pod_name);
        pod["spec"]["hostname"] = pod_name.into();
        pod["spec"]["subdomain"] = self.set["spec"]["serviceName"].clone();
        pod
    }

    /// Report the Pods that existed at the start of the pass.
    fn report(&self, pass: &Pass) -> Result<(), ApiError> {
        let count = |version: &Value| {
            let pods = self.pods().filter(|pod| !is_deleting(pod));
            pods.filter(|pod| has_version(pod, name(version))).count()
        };
        let ready = self.pods().filter(|pod| !is_deleting(pod) && is_ready(pod));
        let ready = ready.count();
        let wanted = usize::try_from(self.end - self.first).unwrap_or(0);
        let updated = count(&self.update);
        let is_complete = self.is_rolling()
            && updated == wanted
            && self.available.len() == wanted
            && self.surplus.is_empty();
        let current = if is_complete {
            &self.update
        } else {
            &self.current
        };
        let status = json!({
            "observedGeneration": self.set["metadata"]["generation"],
            "replicas": self.pods().count(),
            "readyReplicas": ready,
            "availableReplicas": self.available.len(),
            "currentReplicas": count(current),
            "updatedReplicas": updated,
            "currentRevision": name(current),
            "updateRevision": name(&self.update),
        });
        let patch = json!({"status": status});
        pass.patch(&STATEFUL_SETS, self.set, Part::Status, patch)?;
        Ok(())
    }
}
