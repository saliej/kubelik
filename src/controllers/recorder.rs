//! Creation of events.

use serde_json::{Value, json};
use tracing::debug;

use crate::api::document::{name, now_timestamp, text};
use crate::api::{ApiError, EVENTS, FieldValidation, Part, PatchType, Registry, Scope};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventKind {
    Normal,
    Warning,
}

/// Tell users what happened to an object. The same event again only increases its counter.
/// Failures are not important enough to stop the caller.
pub(crate) fn record(
    registry: &Registry,
    object: &Value,
    component: &str,
    kind: EventKind,
    reason: &str,
    message: &str,
) {
    if let Err(error) = try_record(registry, object, component, kind, reason, message) {
        debug!("cannot record an event: {}", error.message);
    }
}

/// Record an event unless it is still known. This is for what stays true in many passes.
pub(crate) fn record_once(
    registry: &Registry,
    object: &Value,
    component: &str,
    kind: EventKind,
    reason: &str,
    message: &str,
) {
    let (scope, event_name) = identify(object, component, reason, message);
    if registry.get(&scope, &event_name).is_err() {
        record(registry, object, component, kind, reason, message);
    }
}

/// Where an event is stored. The same event always has the same name.
fn identify(object: &Value, component: &str, reason: &str, message: &str) -> (Scope, String) {
    let metadata = &object["metadata"];
    let namespace = metadata["namespace"].as_str().unwrap_or("default");
    let scope = Scope {
        resource: &EVENTS,
        namespace: Some(namespace.to_owned()),
    };
    let identity = [text(metadata, &["uid"]), component, reason, message].join("\n");
    // Names of objects can be longer than the names of events may be.
    let prefix: String = name(object).chars().take(200).collect();
    let prefix = prefix.trim_end_matches(['.', '-']);
    let event_name = format!("{prefix}.{:016x}", hash(identity.as_bytes()));
    (scope, event_name)
}

fn try_record(
    registry: &Registry,
    object: &Value,
    component: &str,
    kind: EventKind,
    reason: &str,
    message: &str,
) -> Result<(), ApiError> {
    let metadata = &object["metadata"];
    let (scope, event_name) = identify(object, component, reason, message);
    let now = now_timestamp();

    match registry.get(&scope, &event_name) {
        Ok(existing) => {
            let count = existing["count"].as_i64().unwrap_or(1);
            let patch = json!({"count": count + 1, "lastTimestamp": now});
            registry.patch(
                &scope,
                &event_name,
                Part::Main,
                PatchType::Merge,
                &patch,
                FieldValidation::Ignore,
            )?;
        }
        Err(error) if error.code == 404 => {
            let event = json!({
                "metadata": {"name": event_name},
                "involvedObject": {
                    "apiVersion": object["apiVersion"],
                    "kind": object["kind"],
                    "namespace": metadata["namespace"],
                    "name": metadata["name"],
                    "uid": metadata["uid"],
                    "resourceVersion": metadata["resourceVersion"],
                },
                "type": match kind {
                    EventKind::Normal => "Normal",
                    EventKind::Warning => "Warning",
                },
                "reason": reason,
                "message": message,
                "source": {"component": component},
                "reportingComponent": component,
                "firstTimestamp": now,
                "lastTimestamp": now,
                "count": 1,
            });
            registry.create(&scope, event, FieldValidation::Ignore)?;
        }
        Err(error) => return Err(error),
    }
    Ok(())
}

/// The FNV-1a hash. It never changes, unlike the hashes of the standard library.
pub(super) fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}
