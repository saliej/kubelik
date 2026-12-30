//! Defaults and rules for Deployments, ReplicaSets, StatefulSets, and DaemonSets.

use serde_json::{Value, json};

use super::document::{at, items, object_mut, set_default, text};
use super::error::Cause;
use super::pod;
use super::selector::{matches_labels, selector_of};
use super::storage::validate_claim_spec;
use super::validation::{is_dns_label, labels, not_negative, one_of};

const TEMPLATE: &str = "spec.template";

pub(super) fn set_defaults(workload: &mut Value) {
    let Some(spec) = workload.get_mut("spec").filter(|spec| spec.is_object()) else {
        return;
    };
    set_default(spec, "replicas", 1);
    set_template_defaults(spec);
}

pub(super) fn set_replication_controller_defaults(controller: &mut Value) {
    set_defaults(controller);
    let labels = at(controller, &["spec", "template", "metadata", "labels"]).clone();
    if labels.as_object().is_none_or(serde_json::Map::is_empty) {
        return;
    }
    if let Some(spec) = controller.get_mut("spec") {
        set_default(spec, "selector", labels.clone());
    }
    if let Some(metadata) = controller.get_mut("metadata") {
        set_default(metadata, "labels", labels);
    }
}

/// Set the defaults of the `template` in a workload or a PodTemplate.
pub(super) fn set_template_defaults(spec: &mut Value) {
    if let Some(template) = spec.get_mut("template") {
        pod::set_defaults(template);
    }
}

pub(super) fn set_stateful_set_defaults(set: &mut Value) {
    set_defaults(set);
    let Some(spec) = set.get_mut("spec").filter(|spec| spec.is_object()) else {
        return;
    };
    set_default(spec, "podManagementPolicy", "OrderedReady");
    if object_mut(spec, "persistentVolumeClaimRetentionPolicy").is_some() {
        for key in ["whenDeleted", "whenScaled"] {
            let policy = &mut spec["persistentVolumeClaimRetentionPolicy"];
            set_default(policy, key, "Retain");
        }
    }
    set_default(spec, "revisionHistoryLimit", 10);
    let strategy = set_update_strategy(spec);
    if let Some(rolling) = strategy {
        set_default(rolling, "partition", 0);
        set_default(rolling, "maxUnavailable", 1);
    }
}

pub(super) fn set_daemon_set_defaults(set: &mut Value) {
    let Some(spec) = set.get_mut("spec").filter(|spec| spec.is_object()) else {
        return;
    };
    set_template_defaults(spec);
    set_default(spec, "revisionHistoryLimit", 10);
    let strategy = set_update_strategy(spec);
    if let Some(rolling) = strategy {
        set_default(rolling, "maxUnavailable", 1);
        set_default(rolling, "maxSurge", 0);
    }
}

/// Choose the update strategy. Returns the options of rolling updates if they are used.
fn set_update_strategy(spec: &mut Value) -> Option<&mut Value> {
    object_mut(spec, "updateStrategy")?;
    let strategy = &mut spec["updateStrategy"];
    set_default(strategy, "type", "RollingUpdate");
    if strategy["type"] != "RollingUpdate" {
        return None;
    }
    object_mut(strategy, "rollingUpdate")?;
    strategy.get_mut("rollingUpdate")
}

pub(super) fn set_deployment_defaults(deployment: &mut Value) {
    set_defaults(deployment);
    let Some(spec) = deployment.get_mut("spec").filter(|spec| spec.is_object()) else {
        return;
    };
    set_default(spec, "revisionHistoryLimit", 10);
    set_default(spec, "progressDeadlineSeconds", 600);
    object_mut(spec, "strategy");
    let strategy = &mut spec["strategy"];
    set_default(strategy, "type", "RollingUpdate");
    if strategy["type"] == "RollingUpdate" && object_mut(strategy, "rollingUpdate").is_some() {
        set_default(&mut strategy["rollingUpdate"], "maxUnavailable", "25%");
        set_default(&mut strategy["rollingUpdate"], "maxSurge", "25%");
    }
}

pub(super) fn validate_pod_template(object: &Value, causes: &mut Vec<Cause>) {
    let template = at(object, &["template"]);
    let template_labels = at(template, &["metadata", "labels"]);
    labels(template_labels, "template.metadata.labels", causes);
    pod::validate_spec(at(template, &["spec"]), "template.spec", causes);
    pod::validate_new(at(template, &["spec"]), "template.spec", causes);
}

pub(super) fn validate(workload: &Value, causes: &mut Vec<Cause>) {
    let spec = at(workload, &["spec"]);
    let pod_spec = at(spec, &["template", "spec"]);
    validate_spec(spec, &selector_of(workload), pod_spec, causes);
}

/// Check what all workloads have in common.
fn validate_spec(spec: &Value, selector: &Value, pod_spec: &Value, causes: &mut Vec<Cause>) {
    for key in ["replicas", "minReadySeconds", "revisionHistoryLimit"] {
        not_negative(spec, key, "spec", causes);
    }

    let template_labels = at(spec, &["template", "metadata", "labels"]);
    labels(template_labels, "spec.template.metadata.labels", causes);
    let is_empty = selector["matchLabels"]
        .as_object()
        .is_none_or(|labels| labels.is_empty())
        && items(&selector["matchExpressions"]).is_empty();
    if is_empty {
        causes.push(Cause::required("spec.selector", ""));
    } else {
        let field = "spec.selector.matchLabels";
        labels(&selector["matchLabels"], field, causes);
        match matches_labels(selector, template_labels) {
            Ok(true) => {}
            Ok(false) => causes.push(Cause::invalid(
                "spec.template.metadata.labels",
                template_labels,
                "`selector` does not match template `labels`",
            )),
            Err(error) => causes.push(Cause::invalid("spec.selector", selector, &error)),
        }
    }

    pod::validate_spec(pod_spec, &format!("{TEMPLATE}.spec"), causes);
    pod::validate_new(pod_spec, &format!("{TEMPLATE}.spec"), causes);
    let policy = text(spec, &["template", "spec", "restartPolicy"]);
    // Other values were already reported.
    if ["OnFailure", "Never"].contains(&policy) {
        let field = format!("{TEMPLATE}.spec.restartPolicy");
        causes.push(Cause::unsupported(field, policy, &["Always"]));
    }
}

pub(super) fn validate_deployment(deployment: &Value, causes: &mut Vec<Cause>) {
    validate(deployment, causes);
    let spec = at(deployment, &["spec"]);
    not_negative(spec, "progressDeadlineSeconds", "spec", causes);
    let strategy = at(spec, &["strategy"]);
    one_of(
        strategy,
        &["type"],
        "spec.strategy.type",
        &["Recreate", "RollingUpdate"],
        causes,
    );
    let rolling = at(strategy, &["rollingUpdate"]);
    if strategy["type"] == "Recreate" {
        if !rolling.is_null() {
            causes.push(Cause::forbidden(
                "spec.strategy.rollingUpdate",
                "may not be specified when strategy `type` is 'Recreate'",
            ));
        }
        return;
    }
    let mut limits = Vec::new();
    for key in ["maxUnavailable", "maxSurge"] {
        let value = at(rolling, &[key]);
        match share(value, 100, false) {
            Some(amount) if key == "maxSurge" || value.is_i64() || amount <= 100 => {
                limits.push(amount);
            }
            _ => causes.push(Cause::invalid(
                format!("spec.strategy.rollingUpdate.{key}"),
                value,
                "must be a number that is not negative, or a percentage such as '25%'",
            )),
        }
    }
    if limits == [0, 0] {
        causes.push(Cause::invalid(
            "spec.strategy.rollingUpdate.maxUnavailable",
            &rolling["maxUnavailable"],
            "may not be 0 when `maxSurge` is 0",
        ));
    }
}

pub(super) fn validate_stateful_set(set: &Value, causes: &mut Vec<Cause>) {
    let spec = at(set, &["spec"]);
    let pod_spec = with_claims(spec, at(spec, &["template", "spec"]), "0");
    validate_spec(spec, at(spec, &["selector"]), &pod_spec, causes);
    let templates = items(at(spec, &["volumeClaimTemplates"]));
    for (index, template) in templates.iter().enumerate() {
        let field = format!("spec.volumeClaimTemplates[{index}]");
        let name = &template["metadata"]["name"];
        if !name.as_str().is_some_and(is_dns_label) {
            let detail = "must be a DNS label, because it is the name of a volume";
            causes.push(Cause::invalid(
                format!("{field}.metadata.name"),
                name,
                detail,
            ));
        }
        validate_claim_spec(at(template, &["spec"]), &format!("{field}.spec"), causes);
    }
    one_of(
        spec,
        &["podManagementPolicy"],
        "spec.podManagementPolicy",
        &["OrderedReady", "Parallel"],
        causes,
    );
    for key in ["whenDeleted", "whenScaled"] {
        let field = "persistentVolumeClaimRetentionPolicy";
        one_of(
            spec,
            &[field, key],
            &format!("spec.{field}.{key}"),
            &["Delete", "Retain"],
            causes,
        );
    }
    not_negative(at(spec, &["ordinals"]), "start", "spec.ordinals", causes);
    let rolling = validate_update_strategy(spec, causes);
    let field = "spec.updateStrategy.rollingUpdate";
    not_negative(rolling, "partition", field, causes);
    let limit = at(rolling, &["maxUnavailable"]);
    if !limit.is_null() && share(limit, 100, false).is_none_or(|limit| limit == 0) {
        let detail = "must be a positive number, or a percentage such as '25%'";
        causes.push(Cause::invalid(
            format!("{field}.maxUnavailable"),
            limit,
            detail,
        ));
    }
}

/// Add the volumes that a StatefulSet defines with `volumeClaimTemplates`. They replace volumes with
/// the same name.
pub(crate) fn with_claims(spec: &Value, pod_spec: &Value, pod_name: &str) -> Value {
    let mut pod_spec = pod_spec.clone();
    let claims = items(at(spec, &["volumeClaimTemplates"]));
    if claims.is_empty() || !pod_spec.is_object() {
        return pod_spec;
    }
    let names: Vec<_> = claims
        .iter()
        .map(|claim| text(claim, &["metadata", "name"]))
        .collect();
    let volumes = items(at(&pod_spec, &["volumes"])).iter();
    let mut volumes: Vec<_> = volumes
        .filter(|volume| !names.contains(&text(volume, &["name"])))
        .cloned()
        .collect();
    for name in names {
        let claim = format!("{name}-{pod_name}");
        volumes.push(json!({"name": name, "persistentVolumeClaim": {"claimName": claim}}));
    }
    pod_spec["volumes"] = volumes.into();
    pod_spec
}

pub(super) fn validate_daemon_set(set: &Value, causes: &mut Vec<Cause>) {
    validate(set, causes);
    let rolling = validate_update_strategy(at(set, &["spec"]), causes);
    if rolling.is_null() {
        return;
    }
    let limits = ["maxUnavailable", "maxSurge"].map(|key| {
        let value = at(rolling, &[key]);
        let limit = share(value, 100, true);
        if limit.is_none() {
            let detail = "must be a number that is not negative, or a percentage such as '25%'";
            let field = format!("spec.updateStrategy.rollingUpdate.{key}");
            causes.push(Cause::invalid(field, value, detail));
        }
        limit
    });
    let [Some(max_unavailable), Some(max_surge)] = limits else {
        return;
    };
    if (max_unavailable == 0) == (max_surge == 0) {
        causes.push(Cause::invalid(
            "spec.updateStrategy.rollingUpdate.maxSurge",
            at(rolling, &["maxSurge"]),
            "exactly one of `maxUnavailable` and `maxSurge` must be 0",
        ));
    }
}

/// Check the type of the strategy, and return the options of rolling updates.
fn validate_update_strategy<'a>(spec: &'a Value, causes: &mut Vec<Cause>) -> &'a Value {
    let strategy = at(spec, &["updateStrategy"]);
    one_of(
        strategy,
        &["type"],
        "spec.updateStrategy.type",
        &["OnDelete", "RollingUpdate"],
        causes,
    );
    let rolling = at(strategy, &["rollingUpdate"]);
    if strategy["type"] == "OnDelete" && !rolling.is_null() {
        causes.push(Cause::forbidden(
            "spec.updateStrategy.rollingUpdate",
            "may not be specified when strategy `type` is 'OnDelete'",
        ));
        return &Value::Null;
    }
    rolling
}

/// The identity of the Pods and their volumes cannot change.
pub(super) fn validate_stateful_set_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    validate_update(new, old, causes);
    for key in ["podManagementPolicy", "serviceName", "volumeClaimTemplates"] {
        let path = ["spec", key];
        if at(new, &path) != at(old, &path) {
            causes.push(Cause::forbidden(
                format!("spec.{key}"),
                "updates to this field of a StatefulSet are not possible",
            ));
        }
    }
}

/// Revisions are history, which does not change. Only their number can.
pub(super) fn validate_revision_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    if new["data"] != old["data"] {
        causes.push(Cause::invalid("data", &json!(""), "field is immutable"));
    }
}

/// Convert a number or a percentage of `total` to a number.
pub(crate) fn share(value: &Value, total: i64, round_up: bool) -> Option<i64> {
    if let Some(number) = value.as_i64() {
        return Some(number).filter(|number| *number >= 0);
    }
    let digits = value.as_str()?.strip_suffix('%')?;
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // The limit prevents overflows.
    let percent: i64 = digits.parse().ok().filter(|percent| *percent <= 100_000)?;
    let product = percent.checked_mul(total)?;
    Some(product / 100 + i64::from(round_up && product % 100 != 0))
}

/// The selector decides which Pods belong to the object. Changing it would abandon them.
pub(super) fn validate_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    let path = ["spec", "selector"];
    if at(new, &path) != at(old, &path) {
        let detail = "field is immutable";
        causes.push(Cause::invalid("spec.selector", at(new, &path), detail));
    }
}

/// The names and images of the containers, for tables.
pub(super) fn containers(workload: &Value) -> [String; 2] {
    // CronJobs contain a template for Jobs, which contains the template for Pods.
    let inner = at(workload, &["spec", "jobTemplate"]);
    let workload = if inner.is_null() { workload } else { inner };
    let containers = items(at(workload, &["spec", "template", "spec", "containers"]));
    ["name", "image"].map(|key| {
        let values: Vec<_> = containers.iter().map(|item| text(item, &[key])).collect();
        values.join(",")
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::share;

    #[test]
    fn shares_are_numbers_or_percentages() {
        for (value, round_up, expected) in [
            (json!(3), false, Some(3)),
            (json!("25%"), false, Some(0)),
            (json!("25%"), true, Some(1)),
            (json!("50%"), true, Some(1)),
            (json!("0%"), true, Some(0)),
            (json!(-1), true, None),
            (json!("-1%"), true, None),
            (json!("%"), true, None),
            (json!("5"), true, None),
            (json!("99999999999999999999%"), true, None),
            (json!(null), true, None),
        ] {
            assert_eq!(share(&value, 2, round_up), expected, "{value}");
        }
    }
}
