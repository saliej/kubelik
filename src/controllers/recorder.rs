//! Creation of events.

use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use tracing::debug;

use crate::api::document::{at, name, now_timestamp, parse_timestamp, text};
use crate::api::{ApiError, EVENTS, FieldValidation, Part, PatchType, Registry, Scope};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventKind {
    Normal,
    Warning,
}

/// Tell users what happened to an object. The same event again only increases its counter, and many
/// similar ones become one.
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
    // If the message changes all the time, one combined event is enough. Counting each would cause
    // another pass.
    for message in [message, COMBINED] {
        let (scope, event_name) = identify(object, component, reason, message);
        if registry.get(&scope, &event_name).is_ok() {
            return;
        }
    }
    record(registry, object, component, kind, reason, message);
}

/// This many events that only differ in their message are kept. Upstream uses the same limits.
const MAX_SIMILAR: usize = 10;
const SIMILAR_WINDOW: Duration = Duration::minutes(10);
/// Starts the message of the event that stands for all others.
const COMBINED: &str = "(combined from similar events): ";

/// Whether there are already too many events that only differ in their message.
fn has_many(
    registry: &Registry,
    scope: &Scope,
    object: &Value,
    component: &str,
    reason: &str,
) -> Result<bool, ApiError> {
    let start = OffsetDateTime::now_utc() - SIMILAR_WINDOW;
    let uid = at(object, &["metadata", "uid"]);
    // Their names start with the name of the object.
    let events = registry.list_prefix(scope, &event_prefix(object))?;
    let similar = events.iter().filter(|event| {
        event["reason"] == reason
            && at(event, &["involvedObject", "uid"]) == uid
            && at(event, &["source", "component"]) == component
            && parse_timestamp(text(event, &["lastTimestamp"])).is_some_and(|time| time > start)
    });
    Ok(similar.count() >= MAX_SIMILAR)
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
    let event_name = format!("{}{:016x}", event_prefix(object), hash(identity.as_bytes()));
    (scope, event_name)
}

fn event_prefix(object: &Value) -> String {
    // Names of objects can be longer than the names of events may be.
    let prefix: String = name(object).chars().take(200).collect();
    format!("{}.", prefix.trim_end_matches(['.', '-']))
}

fn try_record(
    registry: &Registry,
    object: &Value,
    component: &str,
    kind: EventKind,
    reason: &str,
    message: &str,
) -> Result<(), ApiError> {
    let (scope, event_name) = identify(object, component, reason, message);
    let find = |event_name: &str| match registry.get(&scope, event_name) {
        Ok(event) => Ok(Some(event)),
        Err(error) if error.code == 404 => Ok(None),
        Err(error) => Err(error),
    };
    if let Some(existing) = find(&event_name)? {
        return repeat(registry, &scope, &existing, message);
    }
    if !has_many(registry, &scope, object, component, reason)? {
        return create(registry, &scope, object, component, kind, reason, message);
    }
    let message = format!("{COMBINED}{message}");
    let (_, event_name) = identify(object, component, reason, COMBINED);
    match find(&event_name)? {
        Some(existing) => repeat(registry, &scope, &existing, &message),
        None => create(registry, &scope, object, component, kind, reason, &message),
    }
}

/// Count an event that happened again.
fn repeat(
    registry: &Registry,
    scope: &Scope,
    event: &Value,
    message: &str,
) -> Result<(), ApiError> {
    let count = event["count"].as_i64().unwrap_or(1).saturating_add(1);
    let patch = json!({"count": count, "lastTimestamp": now_timestamp(), "message": message});
    let ignore = FieldValidation::Ignore;
    let kind = PatchType::Merge;
    registry.patch(scope, name(event), Part::Main, kind, &patch, ignore)?;
    Ok(())
}

fn create(
    registry: &Registry,
    scope: &Scope,
    object: &Value,
    component: &str,
    kind: EventKind,
    reason: &str,
    message: &str,
) -> Result<(), ApiError> {
    let metadata = &object["metadata"];
    let now = now_timestamp();
    let identity = if message.starts_with(COMBINED) {
        COMBINED
    } else {
        message
    };
    let event = json!({
        "metadata": {"name": identify(object, component, reason, identity).1},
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
    registry.create(scope, event, FieldValidation::Ignore)?;
    Ok(())
}

/// The FNV-1a hash. It never changes, unlike the hashes of the standard library.
pub(super) fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Filter;
    use crate::datastore::Store;

    #[test]
    fn similar_events_are_combined() {
        let dir = tempfile::tempdir().expect("create temp directory");
        let store = Store::open(&dir.path().join("kubelik.db")).expect("open datastore");
        let registry = Registry::new(store).expect("create registry");
        let object = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "web", "namespace": "default", "uid": "1"},
        });
        let send = |reason: &str, message: &str| {
            let kind = EventKind::Warning;
            record(&registry, &object, "test", kind, reason, message);
        };
        send("Other", "a");
        for index in 0..15 {
            send("Failed", &format!("attempt {index}"));
        }
        send("Failed", "attempt 3");
        send("Other", "b");
        let scope = Scope {
            resource: &EVENTS,
            namespace: Some("default".to_owned()),
        };
        let list = || registry.list(&scope, &Filter::default()).expect("list").0;
        let events = list();
        assert_eq!(events.len(), 13);
        let find = |message: &str| {
            let mut events = events.iter();
            let event = events.find(|event| event["message"] == message);
            event.expect("event")["count"].clone()
        };
        assert_eq!(find("(combined from similar events): attempt 14"), 5);
        assert_eq!(find("attempt 3"), 2);

        // This would never end otherwise.
        let before = registry.store().revision();
        let kind = EventKind::Warning;
        record_once(&registry, &object, "test", kind, "Failed", "attempt 99");
        assert_eq!(registry.store().revision(), before);
    }
}
