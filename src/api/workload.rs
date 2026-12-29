//! Defaults and rules for Deployments and ReplicaSets.

use serde_json::Value;

use super::document::{at, items, object_mut, set_default, text};
use super::error::Cause;
use super::pod;
use super::selector::matches_labels;
use super::validation::{labels, not_negative, one_of};

const TEMPLATE: &str = "spec.template";

pub(super) fn set_defaults(workload: &mut Value) {
    let Some(spec) = workload.get_mut("spec").filter(|spec| spec.is_object()) else {
        return;
    };
    set_default(spec, "replicas", 1);
    if let Some(template) = spec.get_mut("template") {
        pod::set_defaults(template);
    }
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

pub(super) fn validate(workload: &Value, causes: &mut Vec<Cause>) {
    let spec = at(workload, &["spec"]);
    for key in ["replicas", "minReadySeconds"] {
        not_negative(spec, key, "spec", causes);
    }

    let template_labels = at(spec, &["template", "metadata", "labels"]);
    labels(template_labels, "spec.template.metadata.labels", causes);
    let selector = at(spec, &["selector"]);
    let is_empty = selector["matchLabels"]
        .as_object()
        .is_none_or(|labels| labels.is_empty())
        && items(&selector["matchExpressions"]).is_empty();
    if is_empty {
        causes.push(Cause::required("spec.selector", ""));
    } else {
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

    pod::validate_spec(
        at(spec, &["template", "spec"]),
        &format!("{TEMPLATE}.spec"),
        causes,
    );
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
    for key in ["revisionHistoryLimit", "progressDeadlineSeconds"] {
        not_negative(spec, key, "spec", causes);
    }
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
