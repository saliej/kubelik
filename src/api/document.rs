//! Helpers for JSON documents and object metadata.

use serde_json::{Map, Value};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime, UtcOffset};
use uuid::Uuid;

/// Follow object keys. Returns null if anything on the way is missing.
pub(crate) fn at<'a>(document: &'a Value, path: &[&str]) -> &'a Value {
    path.iter().fold(document, |value, key| {
        value.get(key).unwrap_or(&Value::Null)
    })
}

pub(crate) fn text<'a>(document: &'a Value, path: &[&str]) -> &'a str {
    at(document, path).as_str().unwrap_or_default()
}

pub(crate) fn items(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

/// The object under `key`, created if it is missing. `None` if the types do not fit.
pub(crate) fn object_mut<'a>(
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
pub(crate) fn set_default(document: &mut Value, key: &str, value: impl Into<Value>) {
    // An empty text also means that there is no value, as in upstream.
    let is_missing = |value: &Value| value.is_null() || value == "";
    if let Some(object) = document.as_object_mut()
        && object.get(key).is_none_or(is_missing)
    {
        object.insert(key.to_owned(), value.into());
    }
}

pub(crate) fn set_metadata(document: &mut Value, key: &str, value: impl Into<Value>) {
    if let Some(metadata) = object_mut(document, "metadata") {
        metadata.insert(key.to_owned(), value.into());
    }
}

pub(crate) fn remove_metadata(document: &mut Value, key: &str) {
    if let Some(metadata) = document.get_mut("metadata").and_then(Value::as_object_mut) {
        metadata.remove(key);
    }
}

pub(crate) fn name(document: &Value) -> &str {
    text(document, &["metadata", "name"])
}

pub(crate) fn is_deleting(document: &Value) -> bool {
    !at(document, &["metadata", "deletionTimestamp"]).is_null()
}

pub(crate) fn has_finalizers(document: &Value) -> bool {
    !items(at(document, &["metadata", "finalizers"])).is_empty()
}

/// The current time plus an offset, in the format of Kubernetes timestamps.
pub(crate) fn timestamp(offset: Duration) -> String {
    format_time(OffsetDateTime::now_utc().saturating_add(offset))
}

/// A time in the format of Kubernetes timestamps, which have no fractions.
pub(crate) fn format_time(time: OffsetDateTime) -> String {
    let time = time.to_offset(UtcOffset::UTC);
    time.replace_nanosecond(0)
        .unwrap_or(time)
        .format(&Rfc3339)
        .unwrap_or_default()
}

/// The time in the format of Kubernetes timestamps with fractions. Go clients only accept exactly six
/// digits.
pub(crate) fn precise_timestamp(time: OffsetDateTime) -> String {
    let time = time.to_offset(UtcOffset::UTC);
    let seconds = time.replace_nanosecond(0).unwrap_or(time);
    let seconds = seconds.format(&Rfc3339).unwrap_or_default();
    let seconds = seconds.trim_end_matches('Z');
    format!("{seconds}.{:06}Z", time.microsecond())
}

pub(crate) fn now_timestamp() -> String {
    timestamp(Duration::ZERO)
}

pub(crate) fn parse_timestamp(text: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(text, &Rfc3339).ok()
}

pub(crate) fn new_uid() -> String {
    Uuid::new_v4().to_string()
}

/// Five random characters, without vowels and digits that look like them.
pub(crate) fn random_suffix() -> String {
    const ALPHABET: &[u8] = b"bcdfghjklmnpqrstvwxz2456789";
    Uuid::new_v4().as_bytes()[..5]
        .iter()
        .map(|byte| char::from(ALPHABET[usize::from(*byte) % ALPHABET.len()]))
        .collect()
}

/// List the paths of fields in `input` that `known` does not have.
pub(crate) fn unknown_fields(input: &Value, known: &Value) -> Vec<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precise_timestamps_have_six_digits() {
        for (text, expected) in [
            ("2026-01-01T00:00:00Z", "2026-01-01T00:00:00.000000Z"),
            (
                "2026-01-01T02:00:00.081617031+02:00",
                "2026-01-01T00:00:00.081617Z",
            ),
        ] {
            let time = parse_timestamp(text).expect("time");
            assert_eq!(precise_timestamp(time), expected);
        }
    }
}
