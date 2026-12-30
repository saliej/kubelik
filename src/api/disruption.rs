//! PodDisruptionBudgets, and evictions, which respect them.

use serde_json::{Value, json};

use super::document::{at, is_deleting, items, name, now_timestamp, object_mut, text};
use super::error::Cause;
use super::selector::matches_labels;
use super::validation::one_of;
use super::workload::share;
use super::{
    ApiError, DeleteOptions, FieldValidation, Filter, POD_DISRUPTION_BUDGETS, Part, PatchType,
    Registry, Scope, StoreError,
};

const POLICIES: [&str; 2] = ["AlwaysAllow", "IfHealthyBudget"];

pub(super) fn prepare(budget: &mut Value) {
    budget["status"] = json!({
        "disruptionsAllowed": 0,
        "currentHealthy": 0,
        "desiredHealthy": 0,
        "expectedPods": 0,
    });
}

pub(super) fn validate(budget: &Value, causes: &mut Vec<Cause>) {
    let spec = at(budget, &["spec"]);
    let limits = ["minAvailable", "maxUnavailable"];
    for key in limits {
        let value = &spec[key];
        let is_valid = value.is_null()
            || share(value, 100, false).is_some_and(|amount| value.is_i64() || amount <= 100);
        if !is_valid {
            let detail = "must be a number that is not negative, or a percentage such as '25%'";
            causes.push(Cause::invalid(format!("spec.{key}"), value, detail));
        }
    }
    if limits.iter().all(|key| !spec[*key].is_null()) {
        let detail = "minAvailable and maxUnavailable cannot be both set";
        causes.push(Cause::invalid("spec", spec, detail));
    }
    if let Err(error) = matches_labels(&spec["selector"], &Value::Null) {
        causes.push(Cause::invalid("spec.selector", &spec["selector"], &error));
    }
    let field = "spec.unhealthyPodEvictionPolicy";
    one_of(
        spec,
        &["unhealthyPodEvictionPolicy"],
        field,
        &POLICIES,
        causes,
    );
}

/// Whether a budget is responsible for a Pod.
pub(crate) fn protects(budget: &Value, pod: &Value) -> bool {
    let selector = at(budget, &["spec", "selector"]);
    // An empty selector matches everything, but a missing one nothing.
    !selector.is_null()
        && at(budget, &["metadata", "namespace"]) == at(pod, &["metadata", "namespace"])
        && matches_labels(selector, at(pod, &["metadata", "labels"])).unwrap_or(false)
}

fn is_ready(pod: &Value) -> bool {
    let conditions = items(at(pod, &["status", "conditions"]));
    let mut conditions = conditions.iter();
    conditions.any(|condition| condition["type"] == "Ready" && condition["status"] == "True")
}

/// Refuse an eviction for now. Clients repeat such requests.
fn refuse(message: &str, budget: &Value, detail: &str, seconds: i64) -> ApiError {
    let mut error = ApiError::new(429, "TooManyRequests", message);
    let mut details = json!({
        "name": name(budget),
        "causes": [{"reason": "DisruptionBudget", "message": detail}],
    });
    if seconds > 0 {
        details["retryAfterSeconds"] = seconds.into();
    }
    error.details = Some(details);
    error
}

/// Use up one of the disruptions that a budget allows. Returns its new status.
fn spend(budget: &Value, pod_name: &str) -> Result<Value, ApiError> {
    let number = |path: &[&str]| at(budget, path).as_i64().unwrap_or(0);
    if number(&["status", "observedGeneration"]) < number(&["metadata", "generation"]) {
        let name = name(budget);
        let detail =
            format!("The disruption budget {name} is still being processed by the server.");
        let message = "Cannot evict pod as it would violate the pod's disruption budget.";
        return Err(refuse(message, budget, &detail, 10));
    }
    let allowed = number(&["status", "disruptionsAllowed"]);
    if allowed <= 0 {
        let detail = format!(
            "The disruption budget {} needs {} healthy pods and has {} currently",
            name(budget),
            number(&["status", "desiredHealthy"]),
            number(&["status", "currentHealthy"]),
        );
        let message = "Cannot evict pod as it would violate the pod's disruption budget.";
        return Err(refuse(message, budget, &detail, 0));
    }
    let mut status = budget["status"].clone();
    status["disruptionsAllowed"] = (allowed - 1).into();
    if let Some(disrupted) = object_mut(&mut status, "disruptedPods") {
        disrupted.insert(pod_name.to_owned(), now_timestamp().into());
    }
    Ok(status)
}

impl Registry {
    /// Delete a Pod if its budget allows this.
    pub(crate) fn evict(
        &self,
        scope: &Scope,
        name: &str,
        options: &DeleteOptions,
    ) -> Result<(), ApiError> {
        let eviction = json!({
            "apiVersion": "policy/v1",
            "kind": "Eviction",
            "metadata": {"name": name, "namespace": scope.namespace},
        });
        self.admit("CREATE", scope, name, "eviction", eviction)?;
        let mut options = options.clone();
        // A webhook that refuses the deletion must not use up the budget.
        if let Some(admitted) = self.admit_deletion(scope, name, &options)? {
            options = admitted;
        }
        let pod = self.get(scope, name)?;
        let phase = text(&pod, &["status", "phase"]);
        // Nobody uses such Pods.
        let is_unused = is_deleting(&pod) || ["Pending", "Succeeded", "Failed"].contains(&phase);
        if !is_unused {
            self.spend_disruption(scope, &pod)?;
        }
        let condition = json!({"status": {"conditions": [{
            "type": "DisruptionTarget",
            "observedGeneration": pod["metadata"]["generation"],
            "status": "True",
            "reason": "EvictionByEvictionAPI",
            "message": "Eviction API: evicting",
            "lastTransitionTime": now_timestamp(),
        }]}});
        if !is_deleting(&pod) {
            let kind = PatchType::Strategic;
            let validation = FieldValidation::Ignore;
            self.patch(scope, name, Part::Status, kind, &condition, validation)?;
        }
        let uid = || text(&pod, &["metadata", "uid"]).to_owned();
        options.uid.get_or_insert_with(uid);
        self.delete_admitted(scope, name, &options)?;
        Ok(())
    }

    fn spend_disruption(&self, scope: &Scope, pod: &Value) -> Result<(), ApiError> {
        let budgets = Scope {
            resource: &POD_DISRUPTION_BUDGETS,
            namespace: scope.namespace.clone(),
        };
        loop {
            let (all, _) = self.list(&budgets, &Filter::default())?;
            let own: Vec<_> = all.iter().filter(|budget| protects(budget, pod)).collect();
            let budget = match own.as_slice() {
                [] => return Ok(()),
                [budget] => *budget,
                _ => {
                    let message = "This pod has more than one PodDisruptionBudget, which the \
                                   eviction subresource does not support.";
                    return Err(ApiError::new(500, "InternalError", message));
                }
            };
            if !is_ready(pod) {
                let status = |key: &str| at(budget, &["status", key]).as_i64().unwrap_or(0);
                let always = text(budget, &["spec", "unhealthyPodEvictionPolicy"]) == POLICIES[0];
                let desired = status("desiredHealthy");
                if always || (desired > 0 && status("currentHealthy") >= desired) {
                    return Ok(());
                }
            }
            let object = self.find(&budgets, name(budget))?;
            if object.revision.to_string() != text(budget, &["metadata", "resourceVersion"]) {
                continue;
            }
            let mut new = object.value;
            new["status"] = spend(budget, name(pod))?;
            match self.store.update(&object.key, object.revision, new) {
                Ok(_) => return Ok(()),
                // Changed in the meantime. Decide again.
                Err(StoreError::Conflict { .. } | StoreError::NotFound(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}
