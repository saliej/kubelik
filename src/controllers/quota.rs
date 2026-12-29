//! Shows how much of each ResourceQuota is in use.

use serde_json::{Value, json};
use time::Duration;

use super::Pass;
use crate::api::document::{at, is_deleting};
use crate::api::{ApiError, Part, RESOURCE_QUOTAS, describe_usage};

/// How often to count again, because not every object that a quota can count starts a pass.
const INTERVAL: Duration = Duration::minutes(5);

pub(super) fn reconcile(pass: &mut Pass) -> Result<(), ApiError> {
    let quotas = pass.list(&RESOURCE_QUOTAS)?;
    if !quotas.is_empty() {
        pass.wake_at(pass.now + INTERVAL);
    }
    for quota in quotas.iter().filter(|quota| !is_deleting(quota)) {
        let result = reconcile_one(pass, quota);
        pass.check(quota, result);
    }
    Ok(())
}

fn reconcile_one(pass: &Pass, quota: &Value) -> Result<(), ApiError> {
    let used = pass.registry.used(quota, pass.now)?;
    let hard = at(quota, &["spec", "hard"]);
    let mut status = json!({"used": describe_usage(&used), "hard": hard});
    for key in ["hard", "used"] {
        if status[key].is_null() {
            status[key] = json!({});
        }
        // Merging does not remove entries that are only missing.
        let old = at(quota, &["status", key]).as_object();
        for (name, _) in old.into_iter().flatten() {
            if status[key].get(name).is_none() {
                status[key][name] = Value::Null;
            }
        }
    }
    pass.patch(
        &RESOURCE_QUOTAS,
        quota,
        Part::Status,
        json!({"status": status}),
    )?;
    Ok(())
}
