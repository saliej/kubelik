//! Creates Jobs at the times of a schedule.

use jiff::Timestamp;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::{EventKind, Pass, controller_uid, job, number, owner_reference, record, scope_of, uid};
use crate::api::cron::{Schedule, time_zone};
use crate::api::document::{at, is_deleting, name, parse_timestamp, text};
use crate::api::{ApiError, CRON_JOBS, DeleteOptions, FieldValidation, JOBS, Part};

const COMPONENT: &str = "cronjob-controller";
const SCHEDULED_AT: &str = "batch.kubernetes.io/cronjob-scheduled-timestamp";

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    let cron_jobs = pass.list(&CRON_JOBS)?;
    let jobs = pass.list(&JOBS)?;
    for cron_job in cron_jobs.iter().filter(|item| !is_deleting(item)) {
        let own = jobs
            .iter()
            .filter(|job| controller_uid(job) == Some(uid(cron_job)));
        let result = reconcile_one(pass, cron_job, own.cloned().collect());
        pass.check(cron_job, result);
    }
    Ok(())
}

fn reconcile_one(pass: &mut Pass, cron_job: &Value, mut own: Vec<Value>) -> Result<(), ApiError> {
    own.sort_by_cached_key(|job| {
        let created = text(job, &["metadata", "creationTimestamp"]);
        (created.to_owned(), name(job).to_owned())
    });
    let mut status = cron_job["status"].clone();
    let successes = own
        .iter()
        .map(|job| text(job, &["status", "completionTime"]));
    // Jobs disappear, but the time stays.
    let success = successes
        .chain([text(&status, &["lastSuccessfulTime"])])
        .filter_map(|time| Some((parse_timestamp(time)?, time)))
        .max();
    if let Some((_, time)) = success {
        status["lastSuccessfulTime"] = time.into();
    }
    remove_old_jobs(pass, cron_job, &own)?;
    let is_running = |job: &Value| job::end(job).is_none();
    own.retain(is_running);

    let result = start_job(pass, cron_job, &mut status, &mut own);
    let active = own.iter().map(|job| {
        json!({
            "apiVersion": job["apiVersion"],
            "kind": job["kind"],
            "namespace": job["metadata"]["namespace"],
            "name": job["metadata"]["name"],
            "uid": job["metadata"]["uid"],
        })
    });
    status["active"] = active.collect();
    pass.patch(
        &CRON_JOBS,
        cron_job,
        Part::Status,
        json!({"status": status}),
    )?;
    result
}

/// Create a Job if a scheduled time has passed, and find out when the next one follows.
fn start_job(
    pass: &mut Pass,
    cron_job: &Value,
    status: &mut Value,
    running: &mut Vec<Value>,
) -> Result<(), ApiError> {
    let spec = at(cron_job, &["spec"]);
    if at(spec, &["suspend"]) == true {
        return Ok(());
    }
    let invalid = |error: String| ApiError::new(422, "Invalid", error);
    let schedule = Schedule::parse(text(spec, &["schedule"])).map_err(invalid)?;
    let zone = time_zone(at(spec, &["timeZone"]).as_str()).map_err(invalid)?;
    let now = pass.now.unix_timestamp();
    if let Some(next) = schedule.next(now, &zone)
        && let Ok(next) = OffsetDateTime::from_unix_timestamp(next)
    {
        pass.wake_at(next);
    }

    let last = parse_timestamp(text(status, &["lastScheduleTime"]));
    let created = parse_timestamp(text(cron_job, &["metadata", "creationTimestamp"]));
    let mut after = last.or(created).unwrap_or(pass.now).unix_timestamp();
    if let Some(deadline) = at(spec, &["startingDeadlineSeconds"]).as_i64() {
        after = after.max(now.saturating_sub(deadline).saturating_sub(1));
    }
    // If several times have passed, only the last one counts.
    let Some(time) = schedule.latest(after, now, &zone) else {
        return Ok(());
    };
    match text(spec, &["concurrencyPolicy"]) {
        // The end of the running Job causes another pass.
        "Forbid" if !running.is_empty() => return Ok(()),
        "Replace" => {
            for job in running.drain(..) {
                delete_job(pass, cron_job, &job)?;
            }
        }
        _ => {}
    }
    let local = Timestamp::from_second(time).map(|time| {
        let time = time.to_zoned_datetime(zone);
        time.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()
    });
    let local = local.map_err(|error| invalid(error.to_string()))?;
    let result = create_job(pass, cron_job, time, &local);
    match result {
        Ok(job) => running.push(job),
        // The server stopped after it created the Job, or somebody else uses the name.
        Err(error) if error.reason == "AlreadyExists" => {}
        Err(error) => return Err(error),
    }
    let time = OffsetDateTime::from_unix_timestamp(time).unwrap_or(pass.now);
    status["lastScheduleTime"] = time.format(&Rfc3339).unwrap_or_default().into();
    Ok(())
}

fn create_job(
    pass: &Pass,
    cron_job: &Value,
    time: i64,
    local_time: &str,
) -> Result<Value, ApiError> {
    let template = at(cron_job, &["spec", "jobTemplate"]);
    let mut annotations = at(template, &["metadata", "annotations"]).clone();
    if annotations.is_null() {
        annotations = json!({});
    }
    annotations[SCHEDULED_AT] = local_time.into();
    let job = json!({
        "metadata": {
            // The same time always leads to the same name, so that no Job starts twice.
            "name": format!("{}-{}", name(cron_job), time / 60),
            "labels": template["metadata"]["labels"],
            "annotations": annotations,
            "ownerReferences": [owner_reference(cron_job)],
        },
        "spec": template["spec"],
    });
    let scope = scope_of(&JOBS, cron_job);
    let result = pass.registry.create(&scope, job, FieldValidation::Ignore);
    let (kind, reason, message) = match &result {
        Ok(written) => {
            let message = format!("Created job {}", name(&written.object));
            (EventKind::Normal, "SuccessfulCreate", message)
        }
        Err(error) => {
            let message = format!("Error creating job: {}", error.message);
            (EventKind::Warning, "FailedCreate", message)
        }
    };
    record(pass.registry, cron_job, COMPONENT, kind, reason, &message);
    Ok(result?.object)
}

fn remove_old_jobs(pass: &Pass, cron_job: &Value, own: &[Value]) -> Result<(), ApiError> {
    for (kind, limit) in [
        ("Complete", "successfulJobsHistoryLimit"),
        ("Failed", "failedJobsHistoryLimit"),
    ] {
        let has_ended = |job: &&Value| job::end(job).is_some_and(|end| end["type"] == kind);
        let jobs: Vec<_> = own.iter().filter(has_ended).collect();
        let limit = usize::try_from(number(cron_job, &["spec", limit])).unwrap_or(0);
        let old = jobs.len().saturating_sub(limit);
        for job in jobs.iter().take(old).filter(|job| !is_deleting(job)) {
            delete_job(pass, cron_job, job)?;
        }
    }
    Ok(())
}

fn delete_job(pass: &Pass, cron_job: &Value, job: &Value) -> Result<(), ApiError> {
    let options = DeleteOptions {
        uid: Some(uid(job).to_owned()),
        ..DeleteOptions::default()
    };
    let result = pass
        .registry
        .delete(&scope_of(&JOBS, job), name(job), &options);
    match result {
        Err(error) if error.code == 404 => return Ok(()),
        result => result?,
    };
    let message = format!("Deleted job {}", name(job));
    let kind = EventKind::Normal;
    record(
        pass.registry,
        cron_job,
        COMPONENT,
        kind,
        "SuccessfulDelete",
        &message,
    );
    Ok(())
}
