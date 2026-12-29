//! Events tell users what happened to an object.

use serde_json::Value;
use time::{Duration, OffsetDateTime};

use super::document::{object_mut, parse_timestamp, set_default, text};
use super::error::Cause;
use super::validation::one_of;

/// Events are kept for this time after they last happened, as in upstream Kubernetes.
const LIFETIME: Duration = Duration::HOUR;

pub(super) fn is_expired(event: &Value, now: OffsetDateTime) -> bool {
    [
        &["metadata", "creationTimestamp"][..],
        &["lastTimestamp"],
        &["series", "lastObservedTime"],
    ]
    .iter()
    .filter_map(|path| parse_timestamp(text(event, path)))
    .max()
    .is_none_or(|last| now - last > LIFETIME)
}

pub(super) fn set_defaults(event: &mut Value) {
    set_default(event, "type", "Normal");
    // Clients select by this field, so that it has to exist.
    object_mut(event, "involvedObject");
}

pub(super) fn validate(event: &Value, causes: &mut Vec<Cause>) {
    let namespace = text(event, &["involvedObject", "namespace"]);
    // Events about objects without a namespace are stored in the default namespace.
    let expected = if namespace.is_empty() {
        "default"
    } else {
        namespace
    };
    if text(event, &["metadata", "namespace"]) != expected {
        causes.push(Cause::invalid(
            "involvedObject.namespace",
            &event["involvedObject"]["namespace"],
            "does not match event.namespace",
        ));
    }
    one_of(event, &["type"], "type", &["Normal", "Warning"], causes);
}
