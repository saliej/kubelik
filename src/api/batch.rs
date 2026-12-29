//! Defaults and rules for Jobs and CronJobs.

use serde_json::{Value, json};

use super::cron::{Schedule, time_zone};
use super::document::{at, items, name, object_mut, set_default, text};
use super::error::Cause;
use super::selector::matches_labels;
use super::validation::{is_dns_label, labels, not_negative, one_of};
use super::{pod, workload};

const CONTROLLER_UID: &str = "batch.kubernetes.io/controller-uid";
/// The labels that the Pods of a Job get. The old names are still in use.
const UID_LABELS: [&str; 2] = [CONTROLLER_UID, "controller-uid"];
const NAME_LABELS: [&str; 2] = ["batch.kubernetes.io/job-name", "job-name"];
/// The controller looks at every index in each pass.
const MAX_INDEXES: i64 = 100_000;
const MAX_POLICY_RULES: usize = 20;
/// The controller appends a time of up to 11 characters.
const MAX_CRON_JOB_NAME: usize = 52;

pub(super) fn set_job_defaults(job: &mut Value) {
    let Some(spec) = job.get_mut("spec").filter(|spec| spec.is_object()) else {
        return;
    };
    if at(spec, &["completions"]).is_null() && at(spec, &["parallelism"]).is_null() {
        set_default(spec, "completions", 1);
    }
    set_default(spec, "parallelism", 1);
    set_default(spec, "backoffLimit", 6);
    set_default(spec, "completionMode", "NonIndexed");
    set_default(spec, "suspend", false);
    let has_policy = !at(spec, &["podFailurePolicy"]).is_null();
    let replacement = if has_policy {
        "Failed"
    } else {
        "TerminatingOrFailed"
    };
    set_default(spec, "podReplacementPolicy", replacement);
    let rules = spec.pointer_mut("/podFailurePolicy/rules");
    for rule in rules.and_then(Value::as_array_mut).into_iter().flatten() {
        let conditions = rule.get_mut("onPodConditions");
        for condition in conditions
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            set_default(condition, "status", "True");
        }
    }
    if let Some(template) = spec.get_mut("template") {
        pod::set_defaults(template);
    }
}

pub(super) fn set_cron_job_defaults(cron_job: &mut Value) {
    let Some(spec) = cron_job.get_mut("spec").filter(|spec| spec.is_object()) else {
        return;
    };
    set_default(spec, "concurrencyPolicy", "Allow");
    set_default(spec, "suspend", false);
    set_default(spec, "successfulJobsHistoryLimit", 3);
    set_default(spec, "failedJobsHistoryLimit", 1);
    if let Some(template) = spec.get_mut("jobTemplate") {
        set_job_defaults(template);
    }
}

/// Give a new Job a selector that only matches its own Pods.
pub(super) fn prepare_job(job: &mut Value) {
    job["status"] = json!({});
    let uid = job["metadata"]["uid"].clone();
    let job_name = job["metadata"]["name"].clone();
    let Some(spec) = job.get_mut("spec").filter(|spec| spec.is_object()) else {
        return;
    };
    if at(spec, &["manualSelector"]) == true {
        return;
    }
    set_default(
        spec,
        "selector",
        json!({"matchLabels": {CONTROLLER_UID: uid}}),
    );
    if object_mut(spec, "template").is_none() {
        return;
    }
    let template = &mut spec["template"];
    if object_mut(template, "metadata").is_none() {
        return;
    }
    if let Some(labels) = object_mut(&mut template["metadata"], "labels") {
        for (keys, value) in [(UID_LABELS, &uid), (NAME_LABELS, &job_name)] {
            for key in keys {
                labels.insert(key.to_owned(), value.clone());
            }
        }
    }
}

pub(super) fn validate_job(job: &Value, causes: &mut Vec<Cause>) {
    let spec = at(job, &["spec"]);
    validate_spec(spec, "spec", causes);

    let selector = at(spec, &["selector"]);
    let template_labels = at(spec, &["template", "metadata", "labels"]);
    if at(spec, &["manualSelector"]) == true {
        match matches_labels(selector, template_labels) {
            Ok(true) if !selector.is_null() => {}
            Ok(_) => causes.push(Cause::invalid(
                "spec.template.metadata.labels",
                template_labels,
                "`selector` does not match template `labels`",
            )),
            Err(error) => causes.push(Cause::invalid("spec.selector", selector, &error)),
        }
    } else if *selector != json!({"matchLabels": {CONTROLLER_UID: job["metadata"]["uid"]}}) {
        let detail = "is generated, unless `manualSelector` is true";
        causes.push(Cause::invalid("spec.selector", selector, detail));
    }

    // The Pods use the name and an index as their hostname.
    if let Some(last) = indexes(spec).and_then(|count| count.checked_sub(1))
        && !is_dns_label(&format!("{}-{last}", name(job)))
    {
        let detail = "is too long or not suitable for the hostnames of indexed Pods";
        causes.push(Cause::invalid(
            "metadata.name",
            &job["metadata"]["name"],
            detail,
        ));
    }
}

/// The number of indexes of an indexed Job.
fn indexes(spec: &Value) -> Option<i64> {
    let completions = at(spec, &["completions"]).as_i64();
    completions.filter(|_| at(spec, &["completionMode"]) == "Indexed")
}

fn validate_spec(spec: &Value, field: &str, causes: &mut Vec<Cause>) {
    for key in [
        "parallelism",
        "completions",
        "activeDeadlineSeconds",
        "backoffLimit",
        "ttlSecondsAfterFinished",
    ] {
        not_negative(spec, key, field, causes);
    }
    one_of(
        spec,
        &["completionMode"],
        &format!("{field}.completionMode"),
        &["Indexed", "NonIndexed"],
        causes,
    );
    if at(spec, &["completionMode"]) == "Indexed" {
        let field = format!("{field}.completions");
        match indexes(spec) {
            None => causes.push(Cause::required(field, "when completion mode is Indexed")),
            Some(count) if count > MAX_INDEXES => {
                let detail = format!("must be less than or equal to {MAX_INDEXES}");
                causes.push(Cause::invalid(field, at(spec, &["completions"]), &detail));
            }
            Some(_) => {}
        }
    }
    // These change when a Job counts as finished. Ignoring them would give wrong results.
    for key in ["backoffLimitPerIndex", "maxFailedIndexes", "successPolicy"] {
        if !at(spec, &[key]).is_null() {
            let detail = "is not supported by Konex yet";
            causes.push(Cause::forbidden(format!("{field}.{key}"), detail));
        }
    }

    let policy = text(spec, &["template", "spec", "restartPolicy"]);
    validate_failure_policy(spec, policy, field, causes);

    let field = format!("{field}.template");
    labels(
        at(spec, &["template", "metadata", "labels"]),
        &format!("{field}.metadata.labels"),
        causes,
    );
    pod::validate_spec(
        at(spec, &["template", "spec"]),
        &format!("{field}.spec"),
        causes,
    );
    // Other values were already reported.
    if policy == "Always" {
        causes.push(Cause::required(
            format!("{field}.spec.restartPolicy"),
            "valid values: \"OnFailure\", \"Never\"",
        ));
    }
}

fn validate_failure_policy(
    spec: &Value,
    restart_policy: &str,
    field: &str,
    causes: &mut Vec<Cause>,
) {
    let replacement = ["podReplacementPolicy"];
    let replacement_field = format!("{field}.podReplacementPolicy");
    let policy = at(spec, &["podFailurePolicy"]);
    if policy.is_null() {
        let allowed = ["Failed", "TerminatingOrFailed"];
        one_of(spec, &replacement, &replacement_field, &allowed, causes);
        return;
    }
    one_of(spec, &replacement, &replacement_field, &["Failed"], causes);
    let field = format!("{field}.podFailurePolicy");
    if restart_policy != "Never" {
        let detail = "only Pods with restartPolicy=Never can have a failure policy";
        causes.push(Cause::invalid(&field, &json!(restart_policy), detail));
    }
    let rules = items(at(policy, &["rules"]));
    if rules.len() > MAX_POLICY_RULES {
        let detail = format!("must have at most {MAX_POLICY_RULES} items");
        causes.push(Cause::invalid(
            format!("{field}.rules"),
            &json!(rules.len()),
            &detail,
        ));
    }
    for (index, rule) in rules.iter().enumerate() {
        let field = format!("{field}.rules[{index}]");
        // FailIndex needs a limit per index.
        one_of(
            rule,
            &["action"],
            &format!("{field}.action"),
            &["Count", "FailJob", "Ignore"],
            causes,
        );
        let codes = at(rule, &["onExitCodes"]);
        let conditions = items(at(rule, &["onPodConditions"]));
        if codes.is_null() == conditions.is_empty() {
            let detail = "must specify one of `onExitCodes` and `onPodConditions`";
            causes.push(Cause::invalid(&field, &json!(""), detail));
        }
        if codes.is_null() {
            continue;
        }
        let field = format!("{field}.onExitCodes");
        one_of(
            codes,
            &["operator"],
            &format!("{field}.operator"),
            &["In", "NotIn"],
            causes,
        );
        let values = items(at(codes, &["values"]));
        if values.is_empty() {
            causes.push(Cause::required(format!("{field}.values"), ""));
        } else if codes["operator"] == "In" && values.contains(&json!(0)) {
            let detail = "must not contain 0 for the In operator";
            causes.push(Cause::invalid(format!("{field}.values"), &json!(0), detail));
        }
    }
}

pub(super) fn validate_job_update(new: &Value, old: &Value, causes: &mut Vec<Cause>) {
    workload::validate_update(new, old, causes);
    for key in ["completionMode", "podFailurePolicy", "template"] {
        let path = ["spec", key];
        if at(new, &path) != at(old, &path) {
            let detail = "field is immutable";
            causes.push(Cause::invalid(
                format!("spec.{key}"),
                at(new, &path),
                detail,
            ));
        }
    }
    let completions = |job: &Value| at(job, &["spec", "completions"]).clone();
    // Indexed Jobs can grow and shrink if every index has its own Pod.
    let is_elastic = [new, old].iter().all(|job| {
        at(job, &["spec", "completionMode"]) == "Indexed"
            && completions(job) == *at(job, &["spec", "parallelism"])
    });
    if completions(new) != completions(old) && !is_elastic {
        let detail = "field is immutable, unless the Job is indexed and `parallelism` is the same";
        causes.push(Cause::invalid(
            "spec.completions",
            &completions(new),
            detail,
        ));
    }
}

pub(super) fn validate_cron_job(cron_job: &Value, causes: &mut Vec<Cause>) {
    let spec = at(cron_job, &["spec"]);
    if name(cron_job).len() > MAX_CRON_JOB_NAME {
        let detail = format!("must be no more than {MAX_CRON_JOB_NAME} characters");
        let value = &cron_job["metadata"]["name"];
        causes.push(Cause::invalid("metadata.name", value, &detail));
    }
    let schedule = at(spec, &["schedule"]);
    match schedule.as_str().unwrap_or_default() {
        "" => causes.push(Cause::required("spec.schedule", "")),
        text if text.contains("TZ=") => causes.push(Cause::invalid(
            "spec.schedule",
            schedule,
            "cannot use TZ or CRON_TZ in schedule, use timeZone field instead",
        )),
        text => {
            if let Err(error) = Schedule::parse(text) {
                causes.push(Cause::invalid("spec.schedule", schedule, &error));
            }
        }
    }
    let zone = at(spec, &["timeZone"]);
    if let Some(Err(error)) = zone.as_str().map(|name| time_zone(Some(name))) {
        causes.push(Cause::invalid("spec.timeZone", zone, &error));
    }
    for key in [
        "startingDeadlineSeconds",
        "successfulJobsHistoryLimit",
        "failedJobsHistoryLimit",
    ] {
        not_negative(spec, key, "spec", causes);
    }
    one_of(
        spec,
        &["concurrencyPolicy"],
        "spec.concurrencyPolicy",
        &["Allow", "Forbid", "Replace"],
        causes,
    );
    let template = at(spec, &["jobTemplate"]);
    labels(
        at(template, &["metadata", "labels"]),
        "spec.jobTemplate.metadata.labels",
        causes,
    );
    let field = "spec.jobTemplate.spec";
    let template = at(template, &["spec"]);
    validate_spec(template, field, causes);
    // Every Job needs its own selector.
    for key in ["selector", "manualSelector"] {
        let value = at(template, &[key]);
        if !value.is_null() && value != false {
            let detail = "is generated for the Jobs of a CronJob";
            causes.push(Cause::forbidden(format!("{field}.{key}"), detail));
        }
    }
}
