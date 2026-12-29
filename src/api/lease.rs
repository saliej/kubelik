use serde_json::Value;

use super::document::at;
use super::error::Cause;

/// Leases are renewed regularly, which shows that their holder is alive.
pub(super) fn validate(lease: &Value, causes: &mut Vec<Cause>) {
    let duration = at(lease, &["spec", "leaseDurationSeconds"]);
    if duration.as_i64().is_some_and(|seconds| seconds <= 0) {
        causes.push(Cause::invalid(
            "spec.leaseDurationSeconds",
            duration,
            "must be greater than 0",
        ));
    }
}
