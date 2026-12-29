//! Events tell users what happened to an object.

use serde_json::{Map, Value};
use time::{Duration, OffsetDateTime};

use super::document::{object_mut, parse_timestamp, set_default, text};
use super::error::Cause;
use super::validation::{is_qualified_name, one_of};
use super::{
    ApiError, Edit, FieldValidation, Guard, Part, PatchType, Registry, Scope, Written, patch,
    set_identity,
};

/// Events are kept for this time after they last happened, as in upstream Kubernetes.
const LIFETIME: Duration = Duration::HOUR;

const GROUP: &str = "events.k8s.io";
/// The fields that have other names in this group: first the name there, then the stored one.
const RENAMED: [(&str, &str); 7] = [
    ("deprecatedCount", "count"),
    ("deprecatedFirstTimestamp", "firstTimestamp"),
    ("deprecatedLastTimestamp", "lastTimestamp"),
    ("deprecatedSource", "source"),
    ("note", "message"),
    ("regarding", "involvedObject"),
    ("reportingController", "reportingComponent"),
];
const MAX_NOTE: usize = 1024;

/// Convert a stored event to the form of the group `events.k8s.io`.
pub(crate) fn to_new(event: &Value) -> Value {
    let mut event = rename(event, |(new, stored)| (stored, new));
    event["apiVersion"] = format!("{GROUP}/v1").into();
    event
}

/// Convert an event from the form of the group `events.k8s.io` to the stored one.
pub(crate) fn from_new(event: &Value) -> Result<Value, ApiError> {
    let version = &event["apiVersion"];
    if !version.is_null() && *version != format!("{GROUP}/v1") {
        return Err(ApiError::bad_request(format!(
            "the object has apiVersion {version}, but the request needs \"{GROUP}/v1\""
        )));
    }
    let mut event = rename(event, |names| names);
    if let Some(event) = event.as_object_mut() {
        event.remove("apiVersion");
    }
    Ok(event)
}

fn rename(
    event: &Value,
    direction: fn((&'static str, &'static str)) -> (&'static str, &'static str),
) -> Value {
    let Some(event) = event.as_object() else {
        return event.clone();
    };
    let mut renamed = Map::new();
    for (key, value) in event {
        let mut names = RENAMED.into_iter().map(direction);
        if let Some((_, to)) = names.clone().find(|(from, _)| from == key) {
            renamed.insert(to.to_owned(), value.clone());
        } else if !names.any(|(_, to)| to == key) {
            // Names of the other form do not exist in this one.
            renamed.insert(key.clone(), value.clone());
        }
    }
    renamed.into()
}

/// Check what the group `events.k8s.io` demands of new events, in addition to the usual rules.
pub(crate) fn check_new(event: &Value) -> Result<(), ApiError> {
    let mut causes = Vec::new();
    for field in [
        "eventTime",
        "reportingController",
        "reportingInstance",
        "action",
        "reason",
        "type",
    ] {
        if text(event, &[field]).is_empty() {
            causes.push(Cause::required(field, ""));
        }
    }
    let controller = text(event, &["reportingController"]);
    if !controller.is_empty() && !is_qualified_name(controller) {
        let field = "reportingController";
        causes.push(Cause::invalid(
            field,
            &event[field],
            "must be a qualified name",
        ));
    }
    if text(event, &["note"]).len() > MAX_NOTE {
        let detail = format!("can have at most {MAX_NOTE} bytes");
        causes.push(Cause::invalid("note", &event["note"], &detail));
    }
    if causes.is_empty() {
        return Ok(());
    }
    let name = text(event, &["metadata", "name"]);
    Err(ApiError::invalid(&super::NEW_EVENTS, name, causes))
}

/// Replace the names of fields in a field selector by the stored ones.
pub(crate) fn translate_selector(selector: &str) -> String {
    let parts = selector.split(',').map(str::trim).map(|part| {
        for (new, stored) in RENAMED {
            if let Some(rest) = part.strip_prefix(new)
                && rest.starts_with(['.', '=', '!'])
            {
                return format!("{stored}{rest}");
            }
        }
        part.to_owned()
    });
    parts.collect::<Vec<_>>().join(",")
}

impl Registry {
    /// Apply a patch that is written for the group `events.k8s.io`.
    pub(crate) fn patch_new_event(
        &self,
        scope: &Scope,
        name: &str,
        (patch_type, patch): (PatchType, &Value),
        validation: FieldValidation,
        guard: Guard,
    ) -> Result<Written, ApiError> {
        self.modify(scope, name, Part::Main, validation, guard, |old| {
            let mut new = to_new(old);
            patch::apply(&mut new, patch_type, patch)?;
            let mut new = from_new(&new)?;
            set_identity(scope, &mut new)?;
            Ok(Edit::Other(new))
        })
    }
}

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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn events_are_converted_in_both_directions() {
        let stored = json!({
            "kind": "Event",
            "metadata": {"name": "a"},
            "involvedObject": {"kind": "Pod"},
            "message": "text",
            "count": 2,
            "reason": "Started",
        });
        let new = to_new(&stored);
        assert_eq!(
            new,
            json!({
                "apiVersion": "events.k8s.io/v1",
                "kind": "Event",
                "metadata": {"name": "a"},
                "regarding": {"kind": "Pod"},
                "note": "text",
                "deprecatedCount": 2,
                "reason": "Started",
            })
        );
        assert_eq!(from_new(&new).expect("convert"), stored);
        assert!(from_new(&json!({"apiVersion": "v1"})).is_err());
        assert_eq!(
            translate_selector("regarding.name=a, reason!=b,reportingController=c"),
            "involvedObject.name=a,reason!=b,reportingComponent=c"
        );
    }
}
