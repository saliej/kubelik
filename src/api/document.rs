//! Helpers for JSON documents and object metadata.

use serde_json::{Map, Value};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

/// Follow object keys. Returns null if anything on the way is missing.
pub(super) fn at<'a>(document: &'a Value, path: &[&str]) -> &'a Value {
    path.iter().fold(document, |value, key| {
        value.get(key).unwrap_or(&Value::Null)
    })
}

pub(super) fn text<'a>(document: &'a Value, path: &[&str]) -> &'a str {
    at(document, path).as_str().unwrap_or_default()
}

pub(super) fn items(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

/// The object under `key`, created if it is missing. `None` if the types do not fit.
pub(super) fn object_mut<'a>(
    document: &'a mut Value,
    key: &str,
) -> Option<&'a mut Map<String, Value>> {
    let entry = document
        .as_object_mut()?
        .entry(key)
        .or_insert_with(|| Value::Object(Map::new()));
    if entry.is_null() {
        *entry = Value::Object(Map::new());
    }
    entry.as_object_mut()
}

/// Set a field unless it has a value.
pub(super) fn set_default(document: &mut Value, key: &str, value: impl Into<Value>) {
    if let Some(object) = document.as_object_mut()
        && object.get(key).is_none_or(Value::is_null)
    {
        object.insert(key.to_owned(), value.into());
    }
}

pub(super) fn set_metadata(document: &mut Value, key: &str, value: impl Into<Value>) {
    if let Some(metadata) = object_mut(document, "metadata") {
        metadata.insert(key.to_owned(), value.into());
    }
}

pub(super) fn remove_metadata(document: &mut Value, key: &str) {
    if let Some(metadata) = document.get_mut("metadata").and_then(Value::as_object_mut) {
        metadata.remove(key);
    }
}

pub(super) fn name(document: &Value) -> &str {
    text(document, &["metadata", "name"])
}

pub(super) fn is_deleting(document: &Value) -> bool {
    !at(document, &["metadata", "deletionTimestamp"]).is_null()
}

pub(super) fn has_finalizers(document: &Value) -> bool {
    !items(at(document, &["metadata", "finalizers"])).is_empty()
}

/// The current time plus an offset, in the format of Kubernetes timestamps.
pub(super) fn timestamp(offset: Duration) -> String {
    let time = OffsetDateTime::now_utc() + offset;
    time.replace_nanosecond(0)
        .unwrap_or(time)
        .format(&Rfc3339)
        .unwrap_or_default()
}

pub(super) fn parse_timestamp(text: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(text, &Rfc3339).ok()
}

pub(super) fn new_uid() -> String {
    Uuid::new_v4().to_string()
}

/// Five random characters, without vowels and digits that look like them.
pub(super) fn random_suffix() -> String {
    const ALPHABET: &[u8] = b"bcdfghjklmnpqrstvwxz2456789";
    Uuid::new_v4().as_bytes()[..5]
        .iter()
        .map(|byte| char::from(ALPHABET[usize::from(*byte) % ALPHABET.len()]))
        .collect()
}

/// List the paths of fields in `input` that `known` does not have.
pub(super) fn unknown_fields(input: &Value, known: &Value) -> Vec<String> {
    let mut unknown = Vec::new();
    collect_unknown(input, known, "", &mut unknown);
    unknown
}

fn collect_unknown(input: &Value, known: &Value, path: &str, unknown: &mut Vec<String>) {
    match (input, known) {
        (Value::Object(input), Value::Object(known)) => {
            for (key, value) in input.iter().filter(|(_, value)| !value.is_null()) {
                let path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match known.get(key) {
                    Some(known) => collect_unknown(value, known, &path, unknown),
                    None => unknown.push(path),
                }
            }
        }
        (Value::Array(input), Value::Array(known)) => {
            for (index, (input, known)) in input.iter().zip(known).enumerate() {
                collect_unknown(input, known, &format!("{path}[{index}]"), unknown);
            }
        }
        _ => {}
    }
}
