//! Runs Pods until enough of them succeed.
//!
//! The results of Pods are counted exactly once, even if somebody deletes the Pods or the server
//! stops in between. For this, each Pod has a finalizer until its result is part of the status:
//!
//! 1. The status lists the finished Pods as uncounted, or their indexes as completed.
//! 2. The finalizers of these Pods are removed.
//! 3. The uncounted Pods are added to the counters, and the list is emptied.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};

use super::pods::{self, BATCH, is_active};
use super::{EventKind, Pass, condition, controller_uid, is_ready, number, record, scope_of, uid};
use crate::api::document::{at, is_deleting, items, name, now_timestamp, parse_timestamp, text};
use crate::api::{ApiError, DeleteOptions, JOBS, PODS, Part, Propagation};

const COMPONENT: &str = "job-controller";
const FINALIZER: &str = "batch.kubernetes.io/job-tracking";
const INDEX: &str = "batch.kubernetes.io/job-completion-index";
/// How often an index failed before a Pod was created, and how many failures did not count.
const FAILURES: &str = "batch.kubernetes.io/job-index-failure-count";
const IGNORED: &str = "batch.kubernetes.io/job-index-ignored-failure-count";
const INDEX_VARIABLE: &str = "JOB_COMPLETION_INDEX";
const MANAGER: &str = "kubernetes.io/job-controller";
/// The delay after the first failure. It doubles with every further one.
const FIRST_DELAY: i64 = 10;
const MAX_DELAY: i64 = 600;

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    // The Jobs come first. Otherwise the Job of a new Pod could be missing.
    let jobs = pass.list(&JOBS)?;
    let mut all = pass.list(&PODS)?;
    let mut has_changes = false;
    for job in jobs
        .iter()
        .filter(|job| is_managed(job) && end(job).is_none())
    {
        match claim(pass, job, &all) {
            Ok(changes) => has_changes |= changes,
            Err(error) => pass.check(job, Err(error)),
        }
    }
    if has_changes {
        all = pass.list(&PODS)?;
    }
    for pod in all.iter().filter(|pod| is_tracked(pod)) {
        let is_owner = |job: &&Value| Some(uid(job)) == controller_uid(pod) && !is_deleting(job);
        if !jobs.iter().any(|job| is_owner(&job)) {
            let result = release(pass, pod);
            pass.check(pod, result);
        }
    }
    for job in jobs.iter().filter(|job| is_managed(job)) {
        let own = all
            .iter()
            .filter(|pod| controller_uid(pod) == Some(uid(job)));
        let result = reconcile_one(pass, job, &own.collect::<Vec<_>>());
        pass.check(job, result);
    }
    Ok(())
}

fn is_managed(job: &Value) -> bool {
    !is_deleting(job) && ["", MANAGER].contains(&text(job, &["spec", "managedBy"]))
}

/// Take over Pods without an owner, and let Pods go whose labels do not match any more. Returns
/// whether there were any.
fn claim(pass: &Pass, job: &Value, all: &[Value]) -> Result<bool, ApiError> {
    let own = pods::claim(pass, job, all, |_| true)?;
    let is_owned = |pod: &Value| controller_uid(pod) == Some(uid(job));
    let adopted: Vec<_> = own.iter().filter(|pod| !is_owned(pod)).collect();
    for pod in adopted.iter().filter(|pod| !is_tracked(pod)) {
        let finalizers = items(at(pod, &["metadata", "finalizers"])).iter();
        let all: Vec<_> = finalizers.chain([&FINALIZER.into()]).cloned().collect();
        let patch = json!({"metadata": {"finalizers": all}});
        pass.patch(&PODS, pod, Part::Main, patch)?;
    }
    let owned_before = all.iter().filter(|pod| is_owned(pod)).count();
    Ok(!adopted.is_empty() || own.len() != owned_before)
}

fn is_tracked(pod: &Value) -> bool {
    items(at(pod, &["metadata", "finalizers"]))
        .iter()
        .any(|finalizer| finalizer == FINALIZER)
}

/// Let a Pod go. Its result does not matter, or is already in the status.
fn release(pass: &Pass, pod: &Value) -> Result<(), ApiError> {
    let finalizers = items(at(pod, &["metadata", "finalizers"])).iter();
    let others: Vec<_> = finalizers.filter(|entry| *entry != FINALIZER).collect();
    let patch = json!({"metadata": {"finalizers": others}});
    match pass.patch(&PODS, pod, Part::Main, patch) {
        Err(error) if error.code != 404 => Err(error),
        _ => Ok(()),
    }
}

/// The condition that says how a Job ended.
pub(super) fn end(job: &Value) -> Option<&Value> {
    ["Complete", "Failed"]
        .into_iter()
        .filter_map(|kind| condition(job, kind))
        .find(|condition| condition["status"] == "True")
}

fn is_true(job: &Value, kind: &str) -> bool {
    condition(job, kind).is_some_and(|condition| condition["status"] == "True")
}

fn set_condition(job: &mut Value, kind: &str, status: &str, reason: &str, message: &str) {
    let now = now_timestamp();
    let new = json!({
        "type": kind,
        "status": status,
        "reason": reason,
        "message": message,
        "lastProbeTime": now,
        "lastTransitionTime": now,
    });
    let old = items(at(job, &["status", "conditions"])).iter();
    let others = old.filter(|condition| condition["type"] != kind);
    let conditions: Vec<_> = others.chain([&new]).cloned().collect();
    job["status"]["conditions"] = conditions.into();
}

fn reconcile_one(pass: &mut Pass, job: &Value, own: &[&Value]) -> Result<(), ApiError> {
    if let Some(end) = end(job) {
        return expire(pass, job, end);
    }
    let mut job = job.clone();
    count_results(pass, &mut job, own)?;
    let mut active: Vec<_> = own.iter().copied().filter(|pod| is_active(pod)).collect();
    let stopping = own.iter().filter(|pod| {
        let has_node = !text(pod, &["spec", "nodeName"]).is_empty();
        is_deleting(pod) && has_node && !pods::is_finished(pod)
    });
    let stopping: Vec<_> = stopping.copied().collect();

    if !is_true(&job, "FailureTarget") && !is_true(&job, "SuccessCriteriaMet") {
        decide(pass, &mut job, &active);
    }
    let is_ending = is_true(&job, "FailureTarget") || is_true(&job, "SuccessCriteriaMet");
    let is_suspended = at(&job, &["spec", "suspend"]) == true;
    let mut failure = None;
    // The next pass counts what waited for a replacement.
    let is_uncounted = |pod: &&Value| is_tracked(pod) && pods::is_finished(pod);
    let waits = limit_per_index(&job).is_some() && own.iter().any(is_uncounted);
    if is_ending && active.is_empty() && stopping.is_empty() && !waits {
        finish(pass, &mut job);
    } else if is_ending || is_suspended {
        for pod in active.drain(..) {
            remove(pass, &job, pod)?;
        }
    } else {
        failure = scale(pass, &mut job, own, &mut active, &stopping)?;
    }
    if !is_ending {
        report_suspension(pass, &mut job, is_suspended);
    }

    job["status"]["active"] = active.len().into();
    job["status"]["ready"] = active.iter().filter(|pod| is_ready(pod)).count().into();
    job["status"]["terminating"] = stopping.len().into();
    write_status(pass, &job)?;
    failure.map_or(Ok(()), Err)
}

fn write_status(pass: &Pass, job: &Value) -> Result<(), ApiError> {
    let patch = json!({"status": job["status"]});
    pass.patch(&JOBS, job, Part::Status, patch).map(|_| ())
}

/// Delete a finished Job after the time in its specification.
fn expire(pass: &mut Pass, job: &Value, end: &Value) -> Result<(), ApiError> {
    let Some(seconds) = at(job, &["spec", "ttlSecondsAfterFinished"]).as_i64() else {
        return Ok(());
    };
    let since = parse_timestamp(text(end, &["lastTransitionTime"])).unwrap_or(pass.now);
    let time = since.saturating_add(Duration::seconds(seconds));
    if time > pass.now {
        pass.wake_at(time);
        return Ok(());
    }
    let options = DeleteOptions {
        uid: Some(uid(job).to_owned()),
        propagation: Propagation::Foreground,
        ..DeleteOptions::default()
    };
    let scope = scope_of(&JOBS, job);
    pass.registry.delete(&scope, name(job), &options)?;
    Ok(())
}

/// Move the results of finished Pods to the status.
fn count_results(pass: &Pass, job: &mut Value, own: &[&Value]) -> Result<(), ApiError> {
    let mut completed = completed_indexes(job);
    let mut failed_indexes = failed_indexes(job);
    let mut uncounted = ["succeeded", "failed"].map(|kind| {
        let list = items(at(job, &["status", "uncountedTerminatedPods", kind]));
        list.to_vec()
    });
    let mut done = Vec::new();
    let mut violation = None;
    let only_finished = at(job, &["spec", "podReplacementPolicy"]) == "Failed";
    for pod in own.iter().filter(|pod| is_tracked(pod)) {
        let phase = text(pod, &["status", "phase"]);
        // Pods that are being deleted count as failed, unless the Job waits for their end. The
        // controller releases the Pods that it deletes itself, so that they are not found here.
        // Nobody else ends a Pod that has no node.
        let has_node = !text(pod, &["spec", "nodeName"]).is_empty();
        let is_failed = phase == "Failed" || is_deleting(pod) && !(only_finished && has_node);
        if phase != "Succeeded" && !is_failed {
            continue;
        }
        let action = failure_action(job, pod);
        if phase != "Succeeded"
            && let Some(limit) = limit_per_index(job)
            && let Some(index) = index(pod)
        {
            let action = action.as_ref().map(|(action, _)| *action);
            let exceeds_limit = action != Some("Ignore") && annotated(pod, FAILURES) >= limit;
            if action == Some("FailIndex") || exceeds_limit {
                failed_indexes.insert(index);
            } else if !completed.contains(&index)
                && !failed_indexes.contains(&index)
                && !is_replaced(pod, index, own)
                && !is_true(job, "FailureTarget")
                && !is_true(job, "SuccessCriteriaMet")
            {
                // The next Pod gets the number of failures from this one, so that it has to stay.
                continue;
            }
        }
        done.push(*pod);
        let id = &pod["metadata"]["uid"];
        if uncounted.iter().any(|list| list.contains(id)) {
            continue;
        }
        if phase == "Succeeded" {
            match (is_indexed(job), index(pod)) {
                (false, _) => uncounted[0].push(id.clone()),
                (true, Some(index)) => {
                    completed.insert(index);
                }
                (true, None) => {}
            }
        } else {
            match action {
                Some(("Ignore", _)) => {}
                Some(("FailJob", message)) => {
                    violation.get_or_insert(message);
                    uncounted[1].push(id.clone());
                }
                _ => uncounted[1].push(id.clone()),
            }
        }
    }
    if is_indexed(job) {
        // Indexes can be out of range after the Job was made smaller.
        let limit = number(job, &["spec", "completions"]);
        completed.retain(|index| *index < limit);
        job["status"]["completedIndexes"] = format_indexes(&completed).into();
        job["status"]["succeeded"] = completed.len().into();
        if limit_per_index(job).is_some() {
            failed_indexes.retain(|index| *index < limit && !completed.contains(index));
            job["status"]["failedIndexes"] = format_indexes(&failed_indexes).into();
        }
    }
    if let Some(message) = violation
        && !is_true(job, "SuccessCriteriaMet")
    {
        set_condition(job, "FailureTarget", "True", "PodFailurePolicy", &message);
    }

    if !done.is_empty() {
        let [succeeded, failed] = &uncounted;
        job["status"]["uncountedTerminatedPods"] =
            json!({"succeeded": succeeded, "failed": failed});
        write_status(pass, job)?;
        for pod in done {
            release(pass, pod)?;
        }
    }
    for (kind, list) in ["succeeded", "failed"].into_iter().zip(&uncounted) {
        let count = number(job, &["status", kind]);
        job["status"][kind] = (count + i64::try_from(list.len()).unwrap_or(0)).into();
    }
    job["status"]["uncountedTerminatedPods"] = json!({"succeeded": [], "failed": []});
    Ok(())
}

/// How often each index may fail, if the Job limits that.
fn limit_per_index(job: &Value) -> Option<i64> {
    at(job, &["spec", "backoffLimitPerIndex"]).as_i64()
}

fn annotated(pod: &Value, key: &str) -> i64 {
    let count = text(pod, &["metadata", "annotations", key]);
    // Users can change it.
    count.parse().unwrap_or(0).clamp(0, 1 << 32)
}

/// The number of Pods with the same index before this one.
fn generation(pod: &Value) -> i64 {
    annotated(pod, FAILURES) + annotated(pod, IGNORED)
}

fn is_replaced(pod: &Value, pod_index: i64, own: &[&Value]) -> bool {
    let mut others = own.iter().filter(|other| index(other) == Some(pod_index));
    others.any(|other| generation(other) > generation(pod))
}

/// The action of the first rule of the failure policy that fits, and a description.
fn failure_action<'a>(job: &'a Value, pod: &Value) -> Option<(&'a str, String)> {
    if text(pod, &["status", "phase"]) != "Failed" {
        return None;
    }
    let rules = items(at(job, &["spec", "podFailurePolicy", "rules"]));
    rules.iter().enumerate().find_map(|(index, rule)| {
        let action = text(rule, &["action"]);
        let codes = at(rule, &["onExitCodes"]);
        let pod_name = format!("{}/{}", text(pod, &["metadata", "namespace"]), name(pod));
        if codes.is_null() {
            let wanted = items(at(rule, &["onPodConditions"]));
            let found = wanted.iter().find(|wanted| {
                condition(pod, text(wanted, &["type"]))
                    .is_some_and(|condition| condition["status"] == wanted["status"])
            })?;
            let kind = text(found, &["type"]);
            let message = format!(
                "Pod {pod_name} has condition {kind} matching {action} rule at index {index}"
            );
            return Some((action, message));
        }
        let values = items(at(codes, &["values"]));
        let is_wanted = codes["operator"] == "In";
        let only = text(codes, &["containerName"]);
        ends(pod).find_map(|(container, end)| {
            let code = &end["exitCode"];
            let fits = (only.is_empty() || only == container)
                && *code != 0
                && values.contains(code) == is_wanted;
            let message = format!(
                "Container {container} for pod {pod_name} failed with exit code {code} matching \
                 {action} rule at index {index}"
            );
            fits.then_some((action, message))
        })
    })
}

fn container_statuses(pod: &Value) -> impl Iterator<Item = &Value> {
    ["initContainerStatuses", "containerStatuses"]
        .into_iter()
        .flat_map(|key| items(at(pod, &["status", key])))
}

/// The names of the containers that ended, and how they did.
fn ends(pod: &Value) -> impl Iterator<Item = (&str, &Value)> {
    container_statuses(pod)
        .map(|status| {
            (
                text(status, &["name"]),
                at(status, &["state", "terminated"]),
            )
        })
        .filter(|(_, end)| !end.is_null())
}

/// Find out whether the Job reached its end.
fn decide(pass: &mut Pass, job: &mut Value, active: &[&Value]) {
    let failed = number(job, &["status", "failed"]);
    let succeeded = number(job, &["status", "succeeded"]);
    let limit = number(job, &["spec", "backoffLimit"]);
    let restarts: i64 = active
        .iter()
        .flat_map(|pod| container_statuses(pod))
        .map(|status| number(status, &["restartCount"]))
        .sum();
    let restarts_in_place = at(job, &["spec", "template", "spec", "restartPolicy"]) == "OnFailure";
    if failed > limit || restarts_in_place && restarts > 0 && restarts >= limit {
        let message = "Job has reached the specified backoff limit";
        set_condition(
            job,
            "FailureTarget",
            "True",
            "BackoffLimitExceeded",
            message,
        );
        return;
    }
    if limit_per_index(job).is_some() {
        let failed = i64::try_from(failed_indexes(job).len()).unwrap_or(i64::MAX);
        let limit = at(job, &["spec", "maxFailedIndexes"]).as_i64();
        let failure = if limit.is_some_and(|limit| failed > limit) {
            let message = "Job has exceeded the specified maximal number of failed indexes";
            Some(("MaxFailedIndexesExceeded", message))
        } else if failed > 0 && succeeded + failed >= number(job, &["spec", "completions"]) {
            Some(("FailedIndexes", "Job has failed indexes"))
        } else {
            None
        };
        if let Some((reason, message)) = failure {
            set_condition(job, "FailureTarget", "True", reason, message);
            return;
        }
    }
    if let Some(rule) = matching_success_rule(job) {
        let message = format!("Matched rules at index {rule}");
        let kind = "SuccessCriteriaMet";
        set_condition(job, kind, "True", "SuccessPolicy", &message);
        return;
    }
    let is_complete = match at(job, &["spec", "completions"]).as_i64() {
        Some(completions) => succeeded >= completions,
        // The Pods decide together when the work is done.
        None => succeeded > 0 && active.is_empty(),
    };
    if is_complete {
        let message = "Reached expected number of succeeded pods";
        set_condition(
            job,
            "SuccessCriteriaMet",
            "True",
            "CompletionsReached",
            message,
        );
        return;
    }
    let start = parse_timestamp(text(job, &["status", "startTime"]));
    let limit = at(job, &["spec", "activeDeadlineSeconds"]).as_i64();
    if at(job, &["spec", "suspend"]) != true
        && let Some(limit) = limit
    {
        let deadline = start
            .unwrap_or(pass.now)
            .saturating_add(Duration::seconds(limit));
        if deadline <= pass.now {
            let message = "Job was active longer than specified deadline";
            set_condition(job, "FailureTarget", "True", "DeadlineExceeded", message);
        } else {
            pass.wake_at(deadline);
        }
    }
}

/// The position of the first rule of the success policy that is met.
fn matching_success_rule(job: &Value) -> Option<usize> {
    let rules = items(at(job, &["spec", "successPolicy", "rules"]));
    let completed = completed_indexes(job);
    rules.iter().position(|rule| {
        let wanted = rule["succeededIndexes"].as_str().map(parse_indexes);
        let count = match &wanted {
            Some(wanted) => wanted.intersection(&completed).count(),
            None => completed.len(),
        };
        let needed = rule["succeededCount"].as_u64();
        let needed = needed.and_then(|needed| usize::try_from(needed).ok());
        let needed = needed.or(wanted.map(|wanted| wanted.len()));
        needed.is_some_and(|needed| count >= needed)
    })
}

/// Report the final result, after all Pods ended.
fn finish(pass: &Pass, job: &mut Value) {
    let (kind, target) = if is_true(job, "FailureTarget") {
        ("Failed", "FailureTarget")
    } else {
        ("Complete", "SuccessCriteriaMet")
    };
    let target = condition(job, target).cloned().unwrap_or_default();
    let (reason, message) = (text(&target, &["reason"]), text(&target, &["message"]));
    set_condition(job, kind, "True", reason, message);
    if kind == "Complete" {
        job["status"]["completionTime"] = now_timestamp().into();
        event(pass, job, EventKind::Normal, "Completed", "Job completed");
    } else {
        event(pass, job, EventKind::Warning, reason, message);
    }
    if at(job, &["status", "startTime"]).is_null() {
        job["status"]["startTime"] = now_timestamp().into();
    }
}

fn event(pass: &Pass, job: &Value, kind: EventKind, reason: &str, message: &str) {
    record(pass.registry, job, COMPONENT, kind, reason, message);
}

fn report_suspension(pass: &Pass, job: &mut Value, is_suspended: bool) {
    if is_suspended {
        // The deadline starts again when the Job continues.
        job["status"]["startTime"] = Value::Null;
        if !is_true(job, "Suspended") {
            set_condition(job, "Suspended", "True", "JobSuspended", "Job suspended");
            event(pass, job, EventKind::Normal, "Suspended", "Job suspended");
        }
        return;
    }
    if at(job, &["status", "startTime"]).is_null() {
        job["status"]["startTime"] = now_timestamp().into();
    }
    if is_true(job, "Suspended") {
        set_condition(job, "Suspended", "False", "JobResumed", "Job resumed");
        event(pass, job, EventKind::Normal, "Resumed", "Job resumed");
    }
}

/// Delete a Pod that is not needed any more. This is not a failure of the Pod.
fn remove(pass: &Pass, job: &Value, pod: &Value) -> Result<(), ApiError> {
    release(pass, pod)?;
    match pods::delete(pass, job, COMPONENT, pod) {
        Err(error) if error.code != 404 => Err(error),
        _ => Ok(()),
    }
}

/// Create or delete Pods until the right number runs. Returns why a Pod could not be created.
fn scale(
    pass: &mut Pass,
    job: &mut Value,
    own: &[&Value],
    active: &mut Vec<&Value>,
    stopping: &[&Value],
) -> Result<Option<ApiError>, ApiError> {
    let completions = at(job, &["spec", "completions"]).as_i64();
    if is_indexed(job) {
        let limit = completions.unwrap_or(0);
        let is_wanted = |pod: &&Value| index(pod).is_some_and(|index| index < limit);
        for pod in active.iter().filter(|pod| !is_wanted(pod)) {
            remove(pass, job, pod)?;
        }
        active.retain(is_wanted);
    }
    let parallelism = number(job, &["spec", "parallelism"]);
    let succeeded = number(job, &["status", "succeeded"]);
    let wanted = match completions {
        Some(completions) => {
            let failed = i64::try_from(failed_indexes(job).len()).unwrap_or(0);
            parallelism.min(completions - succeeded - failed)
        }
        // After the first success, the others finish their work.
        None if succeeded > 0 => parallelism.min(i64::try_from(active.len()).unwrap_or(0)),
        None => parallelism,
    };
    let wanted = usize::try_from(wanted).unwrap_or(0);
    if active.len() > wanted {
        active.sort_by_key(|pod| pods::usefulness(pod));
        for pod in active.drain(..active.len() - wanted) {
            remove(pass, job, pod)?;
        }
    }

    let waits = at(job, &["spec", "podReplacementPolicy"]) == "Failed";
    let mut occupying = active.clone();
    if waits {
        occupying.extend(stopping);
    }
    let missing = wanted.saturating_sub(occupying.len()).min(BATCH);
    if missing == 0 {
        return Ok(None);
    }
    let has_own_delays = limit_per_index(job).is_some();
    if !has_own_delays
        && let Some(time) = retry_at(own)
        && time > pass.now
    {
        pass.wake_at(time);
        return Ok(None);
    }
    let mut indexes: Vec<_> = vec![None; missing];
    if is_indexed(job) {
        let mut used = completed_indexes(job);
        used.extend(failed_indexes(job));
        used.extend(occupying.iter().filter_map(|pod| index(pod)));
        if has_own_delays {
            for pod in own.iter().filter(|pod| is_latest(pod, own)) {
                if let Some(index) = index(pod)
                    && !used.contains(&index)
                    && let Some(end) = finished_at(pod)
                    && let time = end.saturating_add(delay(annotated(pod, FAILURES) + 1))
                    && time > pass.now
                {
                    pass.wake_at(time);
                    used.insert(index);
                }
            }
        }
        let free = (0..completions.unwrap_or(0)).filter(|index| !used.contains(index));
        indexes = free.take(missing).map(Some).collect();
    }
    for index in indexes {
        let mut pod = new_pod(job, index);
        if has_own_delays {
            count_failures(job, &mut pod, index, own);
        }
        let created = pods::create(pass, job, COMPONENT, pod);
        if let Err(error) = created {
            return Ok(Some(error));
        }
    }
    Ok(None)
}

/// Whether no other Pod with the same index followed.
fn is_latest(pod: &Value, own: &[&Value]) -> bool {
    index(pod).is_some_and(|index| !is_replaced(pod, index, own))
}

/// Note in a new Pod how often its index failed.
fn count_failures(job: &Value, pod: &mut Value, pod_index: Option<i64>, own: &[&Value]) {
    let mut previous = own.iter().filter(|pod| index(pod) == pod_index);
    let (mut failures, mut ignored) = (0, 0);
    if let Some(previous) = previous.find(|pod| is_latest(pod, own)) {
        (failures, ignored) = (annotated(previous, FAILURES), annotated(previous, IGNORED));
        let action = failure_action(job, previous);
        if action.is_some_and(|(action, _)| action == "Ignore") {
            ignored += 1;
        } else {
            failures += 1;
        }
    }
    let annotations = &mut pod["metadata"]["annotations"];
    annotations[FAILURES] = failures.to_string().into();
    if ignored > 0 {
        annotations[IGNORED] = ignored.to_string().into();
    }
}

/// The delay after a number of failures.
fn delay(failures: i64) -> Duration {
    let factor = 1_i64 << (failures - 1).clamp(0, 10);
    Duration::seconds((FIRST_DELAY * factor).min(MAX_DELAY))
}

/// When Pods may be created again after failures.
fn retry_at(own: &[&Value]) -> Option<OffsetDateTime> {
    let times = |phase: &'static str| {
        let pods = own
            .iter()
            .filter(move |pod| text(pod, &["status", "phase"]) == phase);
        pods.filter_map(|pod| finished_at(pod))
    };
    let success = times("Succeeded").max();
    let failures = times("Failed").filter(|time| success.is_none_or(|success| *time > success));
    let (count, last) = failures.fold((0, None), |(count, last), time| {
        (count + 1, last.max(Some(time)))
    });
    Some(last?.saturating_add(delay(count)))
}

fn finished_at(pod: &Value) -> Option<OffsetDateTime> {
    let ends = ends(pod).filter_map(|(_, end)| parse_timestamp(text(end, &["finishedAt"])));
    ends.max().or_else(|| {
        let ready = condition(pod, "Ready").map(|ready| text(ready, &["lastTransitionTime"]));
        let created = text(pod, &["metadata", "creationTimestamp"]);
        parse_timestamp(ready.unwrap_or(created))
    })
}

fn new_pod(job: &Value, index: Option<i64>) -> Value {
    let mut pod = pods::from_template(job);
    let mut finalizers = items(at(&pod, &["metadata", "finalizers"])).to_vec();
    if !finalizers.iter().any(|entry| entry == FINALIZER) {
        finalizers.push(FINALIZER.into());
    }
    pod["metadata"]["finalizers"] = finalizers.into();
    let Some(index) = index else {
        return pod;
    };
    let hostname = format!("{}-{index}", name(job));
    pod["metadata"]["generateName"] = format!("{hostname}-").into();
    for key in ["labels", "annotations"] {
        if pod["metadata"][key].is_null() {
            pod["metadata"][key] = json!({});
        }
        pod["metadata"][key][INDEX] = index.to_string().into();
    }
    if text(&pod, &["spec", "hostname"]).is_empty() {
        pod["spec"]["hostname"] = hostname.into();
    }
    let path = format!("metadata.labels['{INDEX}']");
    let variable = json!({"name": INDEX_VARIABLE, "valueFrom": {"fieldRef": {"fieldPath": path}}});
    for list in ["initContainers", "containers"] {
        let containers = pod["spec"].get_mut(list).and_then(Value::as_array_mut);
        for container in containers.into_iter().flatten() {
            let mut variables = items(&container["env"]).to_vec();
            if !variables
                .iter()
                .any(|entry| entry["name"] == INDEX_VARIABLE)
            {
                // Other variables can refer to it.
                variables.insert(0, variable.clone());
            }
            container["env"] = variables.into();
        }
    }
    pod
}

fn is_indexed(job: &Value) -> bool {
    at(job, &["spec", "completionMode"]) == "Indexed"
}

fn index(pod: &Value) -> Option<i64> {
    let index = text(pod, &["metadata", "annotations", INDEX]);
    index.parse().ok().filter(|index| *index >= 0)
}

fn completed_indexes(job: &Value) -> BTreeSet<i64> {
    parse_indexes(text(job, &["status", "completedIndexes"]))
}

fn failed_indexes(job: &Value) -> BTreeSet<i64> {
    parse_indexes(text(job, &["status", "failedIndexes"]))
}

fn parse_indexes(text: &str) -> BTreeSet<i64> {
    text.split(',')
        .filter_map(|range| {
            let (first, last) = range.split_once('-').unwrap_or((range, range));
            Some(first.parse::<i64>().ok()?..=last.parse().ok()?)
        })
        .flatten()
        .collect()
}

/// Write indexes like Kubernetes, for example `0,2-4`.
fn format_indexes(indexes: &BTreeSet<i64>) -> String {
    let mut ranges: Vec<(i64, i64)> = Vec::new();
    for index in indexes {
        match ranges.last_mut() {
            Some((_, last)) if *last + 1 == *index => *last = *index,
            _ => ranges.push((*index, *index)),
        }
    }
    let ranges = ranges.iter().map(|(first, last)| match last - first {
        0 => first.to_string(),
        1 => format!("{first},{last}"),
        _ => format!("{first}-{last}"),
    });
    ranges.collect::<Vec<_>>().join(",")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{completed_indexes, format_indexes};

    #[test]
    fn indexes_are_written_as_ranges() {
        for (text, count) in [("", 0), ("3", 1), ("0,1,3-5,7", 6), ("0-99", 100)] {
            let indexes = completed_indexes(&json!({"status": {"completedIndexes": text}}));
            assert_eq!(indexes.len(), count);
            assert_eq!(format_indexes(&indexes), text);
        }
    }
}
