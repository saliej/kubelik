//! Tables for `kubectl get`.

use serde_json::{Value, json};
use time::OffsetDateTime;

use super::configuration::count;
use super::document::{at, is_deleting, items, name, parse_timestamp, text};
use super::resource::Resource;
use super::selector::format_selector;
use super::workload::containers;

/// What each row carries besides its cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowObject {
    Nothing,
    Metadata,
    Full,
}

/// Convert objects to a `meta.k8s.io/v1` table.
pub fn table(
    resource: &Resource,
    objects: &[Value],
    metadata: Value,
    row_object: RowObject,
) -> Value {
    let columns: &[(&str, &str, u8)] = match resource.kind {
        "Pod" => &[
            ("Name", "string", 0),
            ("Ready", "string", 0),
            ("Status", "string", 0),
            ("Restarts", "string", 0),
            ("Age", "string", 0),
            ("IP", "string", 1),
            ("Node", "string", 1),
            ("Nominated Node", "string", 1),
            ("Readiness Gates", "string", 1),
        ],
        "Node" => &[
            ("Name", "string", 0),
            ("Status", "string", 0),
            ("Roles", "string", 0),
            ("Age", "string", 0),
            ("Version", "string", 0),
            ("Internal-IP", "string", 1),
        ],
        "Event" => &[
            ("Last Seen", "string", 0),
            ("Type", "string", 0),
            ("Reason", "string", 0),
            ("Object", "string", 0),
            ("Message", "string", 0),
            ("Count", "integer", 1),
            ("Name", "string", 1),
        ],
        "Deployment" => &[
            ("Name", "string", 0),
            ("Ready", "string", 0),
            ("Up-to-date", "integer", 0),
            ("Available", "integer", 0),
            ("Age", "string", 0),
            ("Containers", "string", 1),
            ("Images", "string", 1),
            ("Selector", "string", 1),
        ],
        "ReplicaSet" => &[
            ("Name", "string", 0),
            ("Desired", "integer", 0),
            ("Current", "integer", 0),
            ("Ready", "integer", 0),
            ("Age", "string", 0),
            ("Containers", "string", 1),
            ("Images", "string", 1),
            ("Selector", "string", 1),
        ],
        "StatefulSet" => &[
            ("Name", "string", 0),
            ("Ready", "string", 0),
            ("Age", "string", 0),
            ("Containers", "string", 1),
            ("Images", "string", 1),
        ],
        "DaemonSet" => &[
            ("Name", "string", 0),
            ("Desired", "integer", 0),
            ("Current", "integer", 0),
            ("Ready", "integer", 0),
            ("Up-to-date", "integer", 0),
            ("Available", "integer", 0),
            ("Node Selector", "string", 0),
            ("Age", "string", 0),
            ("Containers", "string", 1),
            ("Images", "string", 1),
            ("Selector", "string", 1),
        ],
        "ControllerRevision" => &[
            ("Name", "string", 0),
            ("Controller", "string", 0),
            ("Revision", "integer", 0),
            ("Age", "string", 0),
        ],
        "Job" => &[
            ("Name", "string", 0),
            ("Status", "string", 0),
            ("Completions", "string", 0),
            ("Duration", "string", 0),
            ("Age", "string", 0),
            ("Containers", "string", 1),
            ("Images", "string", 1),
            ("Selector", "string", 1),
        ],
        "CronJob" => &[
            ("Name", "string", 0),
            ("Schedule", "string", 0),
            ("Timezone", "string", 0),
            ("Suspend", "boolean", 0),
            ("Active", "integer", 0),
            ("Last Schedule", "string", 0),
            ("Age", "string", 0),
            ("Containers", "string", 1),
            ("Images", "string", 1),
            ("Selector", "string", 1),
        ],
        "Lease" => &[
            ("Name", "string", 0),
            ("Holder", "string", 0),
            ("Age", "string", 0),
        ],
        "Namespace" => &[
            ("Name", "string", 0),
            ("Status", "string", 0),
            ("Age", "string", 0),
        ],
        "ConfigMap" => &[
            ("Name", "string", 0),
            ("Data", "integer", 0),
            ("Age", "string", 0),
        ],
        "Secret" => &[
            ("Name", "string", 0),
            ("Type", "string", 0),
            ("Data", "integer", 0),
            ("Age", "string", 0),
        ],
        _ => &[("Name", "string", 0), ("Age", "string", 0)],
    };
    let now = OffsetDateTime::now_utc();
    let rows: Vec<_> = objects
        .iter()
        .map(|object| {
            let age = age(text(object, &["metadata", "creationTimestamp"]), now);
            let cells = match resource.kind {
                "Event" => event_cells(object, now),
                "Deployment" | "ReplicaSet" => workload_cells(resource, object, age),
                "StatefulSet" => {
                    let [names, images] = containers(object);
                    let ready = at(object, &["status", "readyReplicas"]).as_i64();
                    let wanted = &object["spec"]["replicas"];
                    let ready = format!("{}/{wanted}", ready.unwrap_or(0));
                    json!([name(object), ready, age, names, images])
                }
                "DaemonSet" => daemon_set_cells(object, age),
                "ControllerRevision" => revision_cells(object, age),
                "Job" => job_cells(object, age, now),
                "CronJob" => cron_job_cells(object, age, now),
                "Lease" => {
                    json!([name(object), text(object, &["spec", "holderIdentity"]), age])
                }
                "Pod" => pod_cells(object, age),
                "Node" => node_cells(object, age),
                "Namespace" => {
                    json!([name(object), text(object, &["status", "phase"]), age])
                }
                "ConfigMap" => json!([name(object), count(object), age]),
                "Secret" => json!([name(object), object["type"], count(object), age]),
                _ => json!([name(object), age]),
            };
            let object = match row_object {
                RowObject::Nothing => Value::Null,
                RowObject::Metadata => json!({
                    "kind": "PartialObjectMetadata",
                    "apiVersion": "meta.k8s.io/v1",
                    "metadata": object["metadata"],
                }),
                RowObject::Full => object.clone(),
            };
            json!({"cells": cells, "object": object})
        })
        .collect();
    json!({
        "kind": "Table",
        "apiVersion": "meta.k8s.io/v1",
        "metadata": metadata,
        "columnDefinitions": columns
            .iter()
            .map(|(title, kind, priority)| json!({
                "name": title,
                "type": kind,
                "format": if *title == "Name" { "name" } else { "" },
                "description": "",
                "priority": priority,
            }))
            .collect::<Vec<_>>(),
        "rows": rows,
    })
}

fn or_none(text: &str) -> &str {
    if text.is_empty() { "<none>" } else { text }
}

fn pod_cells(pod: &Value, age: String) -> Value {
    let statuses = items(at(pod, &["status", "containerStatuses"]));
    let ready = statuses
        .iter()
        .filter(|status| status["ready"] == true)
        .count();
    let restarts: i64 = statuses
        .iter()
        .filter_map(|status| status["restartCount"].as_i64())
        .sum();
    // The reason of a waiting or failed container says more than the phase.
    let container_reason = statuses.iter().rev().find_map(|status| {
        ["waiting", "terminated"].iter().find_map(|state| {
            let reason = text(status, &["state", state, "reason"]);
            (!reason.is_empty()).then_some(reason)
        })
    });
    let status = if is_deleting(pod) {
        "Terminating"
    } else if let Some(reason) = container_reason {
        reason
    } else {
        match text(pod, &["status", "reason"]) {
            "" => text(pod, &["status", "phase"]),
            reason => reason,
        }
    };
    json!([
        name(pod),
        format!("{ready}/{}", items(at(pod, &["spec", "containers"])).len()),
        status,
        restarts.to_string(),
        age,
        or_none(text(pod, &["status", "podIP"])),
        or_none(text(pod, &["spec", "nodeName"])),
        or_none(text(pod, &["status", "nominatedNodeName"])),
        "<none>",
    ])
}

fn node_cells(node: &Value, age: String) -> Value {
    let ready = items(at(node, &["status", "conditions"]))
        .iter()
        .find(|condition| condition["type"] == "Ready");
    let mut status = match ready.map(|condition| text(condition, &["status"])) {
        Some("True") => "Ready",
        Some(_) => "NotReady",
        None => "Unknown",
    }
    .to_owned();
    if at(node, &["spec", "unschedulable"]) == true {
        status.push_str(",SchedulingDisabled");
    }
    let labels = at(node, &["metadata", "labels"]).as_object();
    let roles: Vec<_> = labels
        .into_iter()
        .flat_map(|labels| labels.keys())
        .filter_map(|label| label.strip_prefix("node-role.kubernetes.io/"))
        .collect();
    let address = items(at(node, &["status", "addresses"]))
        .iter()
        .find(|address| address["type"] == "InternalIP")
        .map_or("", |address| text(address, &["address"]));
    json!([
        name(node),
        status,
        or_none(&roles.join(",")),
        age,
        text(node, &["status", "nodeInfo", "kubeletVersion"]),
        or_none(address),
    ])
}

fn event_cells(event: &Value, now: OffsetDateTime) -> Value {
    let time = ["lastTimestamp", "eventTime", "firstTimestamp"]
        .iter()
        .map(|key| text(event, &[key]))
        .find(|time| !time.is_empty())
        .unwrap_or_default();
    let object = &event["involvedObject"];
    json!([
        age(time, now),
        event["type"],
        event["reason"],
        format!(
            "{}/{}",
            text(object, &["kind"]).to_lowercase(),
            text(object, &["name"])
        ),
        text(event, &["message"]).trim(),
        event["count"].as_i64().unwrap_or(1),
        name(event),
    ])
}

fn workload_cells(resource: &Resource, workload: &Value, age: String) -> Value {
    let status = |key: &str| at(workload, &["status", key]).as_i64().unwrap_or(0);
    let desired = at(workload, &["spec", "replicas"]).as_i64().unwrap_or(0);
    let [names, images] = containers(workload);
    let selector = format_selector(at(workload, &["spec", "selector"]));
    let name = name(workload);
    let ready = status("readyReplicas");
    if resource.kind == "Deployment" {
        let ready = format!("{ready}/{desired}");
        let (updated, available) = (status("updatedReplicas"), status("availableReplicas"));
        json!([
            name, ready, updated, available, age, names, images, selector
        ])
    } else {
        let current = status("replicas");
        json!([name, desired, current, ready, age, names, images, selector])
    }
}

fn daemon_set_cells(set: &Value, age: String) -> Value {
    let status = |key: &str| at(set, &["status", key]).as_i64().unwrap_or(0);
    let selector = at(set, &["spec", "template", "spec", "nodeSelector"]);
    let selector = format_selector(&json!({"matchLabels": selector}));
    let [names, images] = containers(set);
    json!([
        name(set),
        status("desiredNumberScheduled"),
        status("currentNumberScheduled"),
        status("numberReady"),
        status("updatedNumberScheduled"),
        status("numberAvailable"),
        or_none(&selector),
        age,
        names,
        images,
        format_selector(at(set, &["spec", "selector"])),
    ])
}

fn revision_cells(revision: &Value, age: String) -> Value {
    let owner = items(at(revision, &["metadata", "ownerReferences"]))
        .iter()
        .find(|owner| owner["controller"] == true)
        .map(|owner| {
            // Such as `statefulset.apps/web`.
            let group = text(owner, &["apiVersion"]).split('/').next();
            let kind = text(owner, &["kind"]).to_lowercase();
            format!("{kind}.{}/{}", group.unwrap_or(""), text(owner, &["name"]))
        });
    json!([
        name(revision),
        or_none(owner.as_deref().unwrap_or("")),
        revision["revision"],
        age
    ])
}

fn job_cells(job: &Value, age: String, now: OffsetDateTime) -> Value {
    let condition = |kind: &str| {
        items(at(job, &["status", "conditions"]))
            .iter()
            .find(|condition| condition["type"] == kind && condition["status"] == "True")
    };
    let is_true = |kind: &&str| condition(kind).is_some();
    let status = if let Some(end) = ["Complete", "Failed"].into_iter().find(is_true) {
        end
    } else if is_deleting(job) {
        "Terminating"
    } else {
        let mut others = ["Suspended", "FailureTarget", "SuccessCriteriaMet"].into_iter();
        others.find(is_true).unwrap_or("Running")
    };
    let number = |path: &[&str]| at(job, path).as_i64();
    let succeeded = number(&["status", "succeeded"]).unwrap_or(0);
    let completions = match number(&["spec", "completions"]) {
        Some(wanted) => format!("{succeeded}/{wanted}"),
        None => match number(&["spec", "parallelism"]) {
            Some(parallelism) if parallelism > 1 => format!("{succeeded}/1 of {parallelism}"),
            _ => format!("{succeeded}/1"),
        },
    };
    let failed_at = condition("Failed").map(|end| text(end, &["lastTransitionTime"]));
    let end = failed_at.unwrap_or(text(job, &["status", "completionTime"]));
    let start = parse_timestamp(text(job, &["status", "startTime"]));
    let duration = start.map(|start| {
        let end = parse_timestamp(end).unwrap_or(now);
        short_duration((end - start).whole_seconds().max(0))
    });
    let [names, images] = containers(job);
    json!([
        name(job),
        status,
        completions,
        duration.unwrap_or_default(),
        age,
        names,
        images,
        format_selector(at(job, &["spec", "selector"])),
    ])
}

fn cron_job_cells(cron_job: &Value, created: String, now: OffsetDateTime) -> Value {
    let [names, images] = containers(cron_job);
    let last = match text(cron_job, &["status", "lastScheduleTime"]) {
        "" => "<none>".to_owned(),
        time => age(time, now),
    };
    json!([
        name(cron_job),
        text(cron_job, &["spec", "schedule"]),
        or_none(text(cron_job, &["spec", "timeZone"])),
        at(cron_job, &["spec", "suspend"]) == true,
        items(at(cron_job, &["status", "active"])).len(),
        last,
        created,
        names,
        images,
        "<none>",
    ])
}

fn age(timestamp: &str, now: OffsetDateTime) -> String {
    parse_timestamp(timestamp).map_or_else(
        || "<unknown>".to_owned(),
        |created| short_duration((now - created).whole_seconds().max(0)),
    )
}

/// Format a duration like kubectl: precise when short, rounded down when long.
fn short_duration(seconds: i64) -> String {
    let (minutes, hours, days) = (seconds / 60, seconds / 3600, seconds / 86400);
    let with_rest = |value: i64, unit: &str, rest: i64, rest_unit: &str| match rest {
        0 => format!("{value}{unit}"),
        rest => format!("{value}{unit}{rest}{rest_unit}"),
    };
    match seconds {
        0..120 => format!("{seconds}s"),
        120..600 => with_rest(minutes, "m", seconds % 60, "s"),
        600..10_800 => format!("{minutes}m"),
        10_800..28_800 => with_rest(hours, "h", minutes % 60, "m"),
        28_800..172_800 => format!("{hours}h"),
        172_800..691_200 => with_rest(days, "d", hours % 24, "h"),
        _ if days < 730 => format!("{days}d"),
        _ if days < 2920 => with_rest(days / 365, "y", days % 365, "d"),
        _ => format!("{}y", days / 365),
    }
}

#[cfg(test)]
mod tests {
    use super::short_duration;

    #[test]
    fn durations_are_short() {
        for (seconds, text) in [
            (0, "0s"),
            (119, "119s"),
            (120, "2m"),
            (125, "2m5s"),
            (600, "10m"),
            (10_860, "3h1m"),
            (86_400, "24h"),
            (180_000, "2d2h"),
            (864_000, "10d"),
        ] {
            assert_eq!(short_duration(seconds), text);
        }
    }
}
